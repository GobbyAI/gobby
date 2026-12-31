//! Dormant worktree landing and explicit push.

#[cfg(unix)]
mod authority;
#[cfg(unix)]
mod clone_landing;
#[cfg(unix)]
mod landing;
mod remote;

use crate::{
    checkout_create::checkout_root,
    checkout_gate::Principal,
    checkout_sync::{
        Checkout, checkout, failure, git, local_machine, locate_row, route_refusal, run_blocking,
        storage, succeeded, text, text_argument,
    },
    checkout_tools::NO_PROJECT,
    deletion::Kind,
    effects::MachineEffects,
};
#[cfg(unix)]
use gobby_core::git_child::with_mutation_locks;
use gobby_core::postgres_pool::FenceCapture;
#[cfg(not(unix))]
use gobby_core::postgres_pool::TransactionError;
use gobby_core::{
    admission::Caller,
    domain_error::{DomainError, DomainErrorClass},
    family::FamilyContext,
    git_child::{GitChildError, GitExit},
    postgres_pool::Pool,
};
#[cfg(unix)]
use gobby_source::checkout_guard::{ChangeError, GuardedCheckout, PushError};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// Python's timeout for every merge probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(unix)]
const PUSH_TIMEOUT: Duration = Duration::from_secs(60);
const SCHEMA_IDENTITY_PATH: &str = "src/gobby/storage/schema_expected_identity.json";
const CUTOVER_COMMAND: &str = "uv run gobby cutover --path .";
/// The one answer to a hostile push remote or branch; it never echoes the value.
#[cfg(unix)]
const PUSH_REFUSAL: &str = "Invalid push remote or branch name";

pub(crate) async fn mcp(
    context: &FamilyContext,
    project: Uuid,
    caller: &Principal,
    server: &str,
    tool: &str,
    arguments: &Value,
) -> Option<Result<Value, DomainError>> {
    match (server, tool) {
        ("gobby-worktrees", "merge_worktree") => {
            Some(merge(context, project, caller, arguments).await)
        }
        #[cfg(unix)]
        ("gobby-worktrees", "push_branch") => Some(push(context, project, caller, arguments).await),
        #[cfg(unix)]
        ("gobby-clones", "merge_clone") => {
            Some(clone_landing::merge(context, project, caller, arguments).await)
        }
        _ => None,
    }
}

/// The row behind `worktree_id`, already proven to sit on this machine.
struct Located {
    pool: Arc<Pool>,
    local: Uuid,
    checkout: Checkout,
    #[cfg(unix)]
    fence: FenceCapture,
}

async fn located(
    context: &FamilyContext,
    project: Uuid,
    caller: &Principal,
    arguments: &Value,
    kind: Kind,
    allow_remote: bool,
) -> Result<Result<Located, Value>, DomainError> {
    let key = match kind {
        Kind::Worktree => "worktree_id",
        Kind::Clone => "clone_id",
    };
    let Some(reference) = arguments[key].as_str() else {
        return Ok(Err(failure(format!("{key} must be a string"))));
    };
    let pool = storage(context)?;
    let effects = allow_remote
        .then(|| context.extension::<Arc<dyn MachineEffects>>())
        .flatten();
    let fence = match FenceCapture::current() {
        Some(_) => FenceCapture::current_for(&pool).ok_or_else(|| {
            DomainError::new(
                DomainErrorClass::Forbidden,
                "Checkout request authority belongs to another pool",
            )
        })?,
        None => pool.capture_fence(),
    };
    let Some(local) = local_machine(context) else {
        return Ok(Err(route_refusal("machine_not_found")));
    };
    let row = match locate_row(&pool, kind, project, caller, local, reference).await? {
        Ok(row) => row,
        Err(reply) => return Ok(Err(reply)),
    };
    if let Some(effects) = effects
        && row.get::<_, Uuid>("machine_id") != local
        && !matches!(caller, Principal::Unbound)
    {
        if row.get::<_, Uuid>("project_id") != project
            || matches!(caller, Principal::Route(Caller::ApiKey { machine_id, .. })
                if machine_id.parse::<Uuid>() != Ok(local))
        {
            return Ok(Err(route_refusal("machine_not_owned")));
        }
        return remote::merge(&pool, fence, &**effects, kind, &row, arguments)
            .await
            .map(Err);
    }
    Ok(checkout(kind, &row, local).map(|checkout| Located {
        pool,
        local,
        checkout,
        #[cfg(unix)]
        fence,
    }))
}

/// An optional boolean argument: absent or null is false.
fn flag(arguments: &Value, key: &str) -> Result<bool, Value> {
    match arguments.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(failure(format!("{key} must be a boolean"))),
    }
}

/// Python's `argument or default`: an empty name takes the default too.
fn name_or(arguments: &Value, key: &str, default: &str) -> Result<String, Value> {
    Ok(text_argument(arguments, key, None)?
        .filter(|name| !name.is_empty())
        .unwrap_or(default)
        .to_owned())
}

macro_rules! refuse {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(refusal) => return Ok(refusal),
        }
    };
}

fn probe_error(error: GitChildError) -> DomainError {
    DomainError::new(DomainErrorClass::Unavailable, error.to_string())
}

/// Run one probe and return its exit code.
fn exit(path: &Path, args: &[&str]) -> Result<Option<i32>, DomainError> {
    match git(path, args, PROBE_TIMEOUT).map_err(probe_error)?.status {
        GitExit::Code(code) => Ok(Some(code)),
        GitExit::Signaled => Ok(None),
    }
}

/// Run one probe and return its trimmed stdout when it succeeded.
fn output(path: &Path, args: &[&str]) -> Result<Result<String, String>, DomainError> {
    let output = git(path, args, PROBE_TIMEOUT).map_err(probe_error)?;
    Ok(if succeeded(&output) {
        Ok(text(&output.stdout).trim().to_owned())
    } else {
        Err(text(&output.stderr).trim().to_owned())
    })
}

/// Python's `_worktree_path_for_branch`: the first registration holding `branch`.
fn worktree_path_for_branch(repo: &Path, branch: &str) -> Option<String> {
    let listed = git(repo, &["worktree", "list", "--porcelain"], PROBE_TIMEOUT).ok()?;
    if !succeeded(&listed) {
        return None;
    }
    let listing = text(&listed.stdout);
    let mut path: Option<&str> = None;
    for line in listing.split('\n') {
        if line.is_empty() {
            path = None;
        } else if let Some(found) = line.strip_prefix("worktree ") {
            path = Some(found);
        } else if let Some(reference) = line.strip_prefix("branch ") {
            let held = reference.strip_prefix("refs/heads/").unwrap_or(reference);
            if held == branch
                && let Some(found) = path.filter(|found| !found.is_empty())
            {
                return Some(found.to_owned());
            }
        }
    }
    None
}

async fn merge_state(
    pool: &Pool,
    id: Uuid,
    version: &str,
) -> Result<Option<(Option<String>, Option<Uuid>)>, DomainError> {
    let row = pool
        .get()
        .await
        .map_err(DomainError::internal)?
        .query_opt(
            "SELECT status, task_id FROM worktrees WHERE id=$1 AND xmin::text=$2",
            &[&id, &version],
        )
        .await
        .map_err(DomainError::internal)?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

async fn merge(
    context: &FamilyContext,
    project: Uuid,
    caller: &Principal,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let admitted =
        refuse!(located(context, project, caller, arguments, Kind::Worktree, true).await?);
    let (pool, local, checkout) = (&admitted.pool, admitted.local, &admitted.checkout);
    let id = checkout.id;
    let Some(branch) = checkout.branch.clone() else {
        return Ok(failure(format!(
            "Detached worktree '{id}' cannot be merged"
        )));
    };
    if refuse!(flag(arguments, "push")) {
        return Ok(failure(
            "merge_worktree is local-only and never pushes to remote. Use the explicit PR \
             delivery flow for remote publication.",
        ));
    }
    if refuse!(flag(arguments, "prefer_remote")) {
        return Ok(failure(
            "merge_worktree merges into the local target branch; remote target refs are only \
             valid in the PR delivery flow.",
        ));
    }
    let source = refuse!(name_or(arguments, "source_branch", &branch));
    let target = refuse!(name_or(arguments, "target_branch", &checkout.base));
    if target.starts_with("origin/") {
        return Ok(failure(format!(
            "merge_worktree requires a local target branch, got remote ref '{target}'"
        )));
    }
    let Some(repo) = checkout_root(pool, local, project).await? else {
        return Ok(failure(NO_PROJECT));
    };
    let version = checkout.version.as_str();
    let Some((status, task)) = merge_state(pool, id, version).await? else {
        return Ok(failure("Worktree changed during merge reconciliation"));
    };
    let names = Names {
        repo,
        worktree: checkout.path.clone(),
        branch,
        base: checkout.base.clone(),
        source,
        target,
    };
    let merged = status.as_deref() == Some("merged");
    #[cfg(unix)]
    let authority_root = names.repo.clone();
    #[cfg(unix)]
    let authority = authority::WorktreeAuthority::new(&admitted, project, caller, &authority_root);
    #[cfg(unix)]
    let _mutation_lock = authority::lock_repository(&names.repo).await;
    let (names, probe) = run_blocking(move || {
        let probe = names.probe(merged);
        (names, probe)
    })
    .await?;
    let target_worktree = match probe? {
        Probe::Refused(refusal) => return Ok(refusal),
        #[cfg(unix)]
        Probe::Unreconciled(target_worktree) => {
            return landing::land(context.home(), &names, target_worktree, &authority, task).await;
        }
        #[cfg(not(unix))]
        Probe::Unreconciled(target_worktree) => {
            drop(target_worktree);
            return Err(DomainError::new(
                DomainErrorClass::Unavailable,
                "Checkout tools are not active",
            ));
        }
        Probe::Reconciled(target_worktree) => target_worktree,
    };
    let cutover_required = names.cutover_required(pool, task).await?;
    let merge_cwd = target_worktree
        .clone()
        .map_or_else(|| names.repo.clone(), PathBuf::from);
    let (names, settled) = run_blocking(move || {
        let settled = names.settle(&merge_cwd);
        (names, settled)
    })
    .await?;
    let (sha, mark) = match settled? {
        Ok(settled) => settled,
        Err(stderr) => {
            return Ok(json!({
                "success": false,
                "error": format!(
                    "Source is already merged into the local target branch, but failed to determine target SHA: {stderr}"
                ),
                "worktree_path": names.worktree,
                "project_path": names.project_path(),
                "target_worktree_path": target_worktree,
                "source_branch": names.source,
                "target_branch": names.target,
                "merged": true,
                "pushed": false,
            }));
        }
    };
    if mark {
        #[cfg(unix)]
        let changed = u64::from(authority.settle().await?);
        #[cfg(not(unix))]
        let changed = pool
            .transaction(None, async |tx| -> Result<_, TransactionError> {
                tx.execute(
                    "UPDATE worktrees SET status='merged',merged_at=now(),cleanup_after=now(), \
                 cleanup_target_branch=NULL,updated_at=now() WHERE id=$1 AND machine_id=$2 \
                 AND status IS DISTINCT FROM 'deleting' AND xmin::text=$3",
                    &[&id, &local, &version],
                )
                .await
            })
            .await
            .map_err(DomainError::internal)?;
        if changed == 0 {
            return Ok(failure("Worktree changed during merge reconciliation"));
        }
    }
    let mut answer = json!({
        "message": format!(
            "{} is already merged into local {}; reconciled completed merge",
            names.source, names.target
        ),
        "worktree_path": names.worktree,
        "project_path": names.project_path(),
        "target_worktree_path": target_worktree,
        "source_branch": names.source,
        "target_branch": names.target,
        "merged": true,
        "reconciled": true,
        "pushed": false,
        "merge_sha": sha,
        "target_head_sha": sha,
        "commit_sha": sha,
        "cutover_required": cutover_required,
    });
    if cutover_required {
        answer["changed_schema_identity_path"] = json!(SCHEMA_IDENTITY_PATH);
        answer["cutover_command"] = json!(CUTOVER_COMMAND);
    }
    Ok(answer)
}

/// What part A's Git probes decided.
enum Probe {
    /// A refusal answer, with the resolved paths and names.
    Refused(Value),
    /// The call needs part B's merge.
    Unreconciled(Option<String>),
    /// The row is merged and the target holds the source; the target's worktree, if any.
    Reconciled(Option<String>),
}

/// The checkout and branch names one merge call resolved.
struct Names {
    repo: PathBuf,
    worktree: String,
    branch: String,
    base: String,
    source: String,
    target: String,
}

impl Names {
    fn project_path(&self) -> String {
        self.repo.to_string_lossy().into_owned()
    }

    fn source_ref(&self) -> String {
        format!("refs/heads/{}", self.source)
    }

    fn target_ref(&self) -> String {
        format!("refs/heads/{}", self.target)
    }

    fn missing(&self, error: String) -> Probe {
        Probe::Refused(json!({
            "success": false,
            "error": error,
            "worktree_path": self.worktree,
            "project_path": self.project_path(),
            "source_branch": self.source,
            "target_branch": self.target,
        }))
    }

    /// Both refs exist, then whether a merged row's source is already in the target.
    fn probe(&self, merged: bool) -> Result<Probe, DomainError> {
        let target_worktree = worktree_path_for_branch(&self.repo, &self.target);
        let (source_ref, target_ref) = (self.source_ref(), self.target_ref());
        if exit(
            &self.repo,
            &["show-ref", "--verify", "--quiet", &target_ref],
        )? != Some(0)
        {
            let target = &self.target;
            return Ok(self.missing(format!("Local target branch '{target}' not found")));
        }
        if exit(
            &self.repo,
            &["show-ref", "--verify", "--quiet", &source_ref],
        )? != Some(0)
        {
            let source = &self.source;
            return Ok(self.missing(format!("Local source branch '{source}' not found")));
        }
        if !merged {
            return Ok(Probe::Unreconciled(target_worktree));
        }
        let merge_cwd = target_worktree
            .as_deref()
            .map_or_else(|| self.repo.clone(), PathBuf::from);
        let contained = exit(
            &merge_cwd,
            &["merge-base", "--is-ancestor", &source_ref, &target_ref],
        )?;
        Ok(if contained == Some(0) {
            Probe::Reconciled(target_worktree)
        } else {
            Probe::Unreconciled(target_worktree)
        })
    }

    /// The target's tip, and whether the row's own branch is in its base.
    fn settle(&self, merge_cwd: &Path) -> Result<Result<(String, bool), String>, DomainError> {
        let sha = match output(merge_cwd, &["rev-parse", &self.target_ref()])? {
            Ok(sha) => sha,
            Err(stderr) => return Ok(Err(stderr)),
        };
        let mark = (self.source == self.branch && self.target == self.base)
            || exit(
                merge_cwd,
                &[
                    "merge-base",
                    "--is-ancestor",
                    &format!("refs/heads/{}", self.branch),
                    &format!("refs/heads/{}", self.base),
                ],
            )? == Some(0);
        Ok(Ok((sha, mark)))
    }

    /// Python's `_source_changed_schema_identity` for a reconciled row: the fork the landing
    /// merge records, else for the row's own branch the newest landing receipt's
    /// `integration_base`, else the task's recorded base.
    async fn cutover_required(&self, pool: &Pool, task: Option<Uuid>) -> Result<bool, DomainError> {
        let (repo, source_ref, target_ref) =
            (self.repo.clone(), self.source_ref(), self.target_ref());
        let fork =
            run_blocking(move || landed_source_fork(&repo, &source_ref, &target_ref)).await??;
        let fork = match (fork, task) {
            (Some(fork), _) => fork,
            (None, Some(task)) if self.source == self.branch => {
                let (repo, source_ref) = (self.repo.clone(), self.source_ref());
                let landed =
                    run_blocking(move || output(&repo, &["rev-parse", "--verify", &source_ref]))
                        .await??
                        .unwrap_or_default();
                match task_fork(pool, task, &landed).await? {
                    Some(fork) => fork,
                    None => return Ok(false),
                }
            }
            (None, _) => return Ok(false),
        };
        let (repo, source_ref) = (self.repo.clone(), self.source_ref());
        run_blocking(move || {
            // The task's recorded fork is stored text: --end-of-options keeps a value that
            // starts with '-' a revision, which Git then refuses (#26888).
            match git(
                &repo,
                &[
                    "diff",
                    "--quiet",
                    "--end-of-options",
                    &fork,
                    &source_ref,
                    "--",
                    SCHEMA_IDENTITY_PATH,
                ],
                PROBE_TIMEOUT,
            ) {
                Ok(output) if output.status == GitExit::Code(1) => true,
                Ok(output) if output.status == GitExit::Code(0) => false,
                // Git's own report can name paths and remotes, so only the exit is logged.
                Ok(output) => {
                    tracing::warn!(status = ?output.status, "schema identity provenance check failed");
                    false
                }
                Err(error) => {
                    tracing::warn!(%error, "schema identity provenance check failed");
                    false
                }
            }
        })
        .await
    }
}

/// `_landing_fork.landed_source_fork`: the merge base of the source and the target just
/// before its landing merge, or `None` for a fast-forward landing.
fn landed_source_fork(
    repo: &Path,
    source_ref: &str,
    target_ref: &str,
) -> Result<Option<String>, DomainError> {
    let range = format!("{source_ref}..{target_ref}");
    let Ok(landings) = output(
        repo,
        &[
            "rev-list",
            "--first-parent",
            "--ancestry-path",
            "--reverse",
            &range,
        ],
    )?
    else {
        return Ok(None);
    };
    let Some(oldest) = landings.split_whitespace().next() else {
        return Ok(None);
    };
    let before_landing = format!("{oldest}^1");
    if exit(
        repo,
        &["merge-base", "--is-ancestor", source_ref, &before_landing],
    )? != Some(1)
    {
        return Ok(None);
    }
    Ok(output(repo, &["merge-base", source_ref, &before_landing])?
        .ok()
        .filter(|fork| !fork.is_empty()))
}

/// The fork a fast-forward landing of `landed` took: the newest matching landing receipt's
/// `integration_base` (`_landing_fork.receipt_integration_base`), else the task's recorded
/// base commit.
async fn task_fork(pool: &Pool, task: Uuid, landed: &str) -> Result<Option<String>, DomainError> {
    let conn = pool.get().await.map_err(DomainError::internal)?;
    if !landed.is_empty() {
        let receipts = conn
            .query(
                "SELECT body FROM task_comments WHERE task_id=$1 AND author_type='close_receipt' \
                 ORDER BY created_at DESC, id DESC",
                &[&task],
            )
            .await
            .map_err(DomainError::internal)?;
        for row in receipts {
            let Ok(Value::Object(body)) = serde_json::from_str::<Value>(&row.get::<_, String>(0))
            else {
                continue;
            };
            let (Some("landing"), Some(commit), Some(Value::Object(facts))) = (
                body.get("kind").and_then(Value::as_str),
                body.get("commit_sha").and_then(Value::as_str),
                body.get("facts"),
            ) else {
                continue;
            };
            if landed != commit && facts.get("landed_tip").and_then(Value::as_str) != Some(landed) {
                continue;
            }
            if let Some(base) = facts.get("integration_base").and_then(Value::as_str)
                && base.len() == 40
                && base
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            {
                return Ok(Some(base.to_owned()));
            }
        }
    }
    Ok(conn
        .query_opt(
            "SELECT base_commit_sha FROM task_artifacts WHERE task_id=$1",
            &[&task],
        )
        .await
        .map_err(DomainError::internal)?
        .and_then(|row| row.get::<_, Option<String>>(0))
        .filter(|fork| !fork.is_empty()))
}

/// A push remote or branch Git would read as an option, a forced update, a refspec or a
/// transport (named difference: Python passes the names to Git raw).
#[cfg(unix)]
fn hostile(name: &str) -> bool {
    name.is_empty()
        || name.starts_with(['-', '+'])
        || name.contains(':')
        || name.chars().any(char::is_control)
}

#[cfg(unix)]
async fn push(
    context: &FamilyContext,
    project: Uuid,
    caller: &Principal,
    arguments: &Value,
) -> Result<Value, DomainError> {
    let admitted =
        refuse!(located(context, project, caller, arguments, Kind::Worktree, false).await?);
    let checkout = &admitted.checkout;
    let id = checkout.id;
    let Some(branch) = checkout.branch.as_deref() else {
        return Ok(failure(format!(
            "Detached worktree '{id}' cannot be pushed"
        )));
    };
    let source = refuse!(name_or(arguments, "branch", branch));
    let remote = refuse!(text_argument(arguments, "remote", Some("origin"))).unwrap_or("origin");
    let target = refuse!(name_or(arguments, "target_branch", &source));
    let force_with_lease = refuse!(flag(arguments, "force_with_lease"));
    if [remote, source.as_str(), target.as_str()]
        .into_iter()
        .any(hostile)
    {
        return Ok(failure(PUSH_REFUSAL));
    }
    let Some(root) = checkout_root(&admitted.pool, admitted.local, project).await? else {
        return Ok(failure(NO_PROJECT));
    };
    let authority = authority::WorktreeAuthority::new(&admitted, project, caller, &root);
    let _lock = authority::lock_repository(&root).await;
    let mut answer = json!({
        "worktree_id": id,
        "worktree_path": checkout.path,
        "branch": source,
        "remote": remote,
        "target_branch": target,
        "force_with_lease": force_with_lease,
        "error": null,
        "stdout": "",
        "stderr": "",
    });
    let result = async {
        let project = GuardedCheckout::open(&root, PUSH_TIMEOUT)
            .await
            .map_err(|e| PushError::Change(ChangeError::Refused(e)))?;
        let worktree = GuardedCheckout::open(Path::new(&checkout.path), PUSH_TIMEOUT)
            .await
            .map_err(|e| PushError::Change(ChangeError::Refused(e)))?;
        if !project.owns_repository_of(&worktree) {
            return Err(PushError::Change(ChangeError::Refused(
                gobby_source::merge::GitVerificationError::RefusedCheckout,
            )));
        }
        let identity = project
            .repository_id()
            .await
            .map_err(|e| PushError::Change(ChangeError::Refused(e)))?;
        let Some(lock) =
            crate::checkout_locks::target(context.home(), identity).map_err(|error| {
                PushError::Change(ChangeError::Denied(DomainError::internal(error)))
            })?
        else {
            return Err(PushError::Change(ChangeError::Denied(DomainError::new(
                DomainErrorClass::Conflict,
                "Target checkout is busy",
            ))));
        };
        let pushed = with_mutation_locks(
            vec![lock],
            worktree.push(&authority, remote, &source, &target, force_with_lease),
        )
        .await?;
        project
            .current()
            .map_err(|_| PushError::Change(ChangeError::Unsettled))?;
        Ok(pushed)
    }
    .await;
    let error = match result {
        Ok(output) => {
            let stderr = text(&output.stderr);
            answer["stdout"] = json!(text(&output.stdout));
            answer["stderr"] = json!(stderr);
            if succeeded(&output) {
                return Ok(answer);
            }
            stderr.trim().to_owned()
        }
        Err(PushError::MissingRemote) => {
            let stderr = format!(
                "fatal: '{remote}' does not appear to be a git repository\nfatal: Could not read from remote repository.\n\nPlease make sure you have the correct access rights\nand the repository exists.\n"
            );
            answer["stderr"] = json!(stderr);
            stderr.trim().to_owned()
        }
        Err(PushError::RefusedRemote) => "Push remote credentials or transport refused".into(),
        Err(PushError::Change(ChangeError::Refused(error))) => landing::guard_error(error),
        Err(PushError::Change(ChangeError::Denied(error))) => {
            if error.class() == DomainErrorClass::Conflict
                && error.message() == "Target checkout is busy"
            {
                return Ok(failure(error.message()));
            }
            return Err(error);
        }
        Err(PushError::Change(ChangeError::Unsettled)) => {
            answer["error_code"] = json!("push_unsettled");
            "Push outcome is unsettled".into()
        }
    };
    answer["success"] = json!(false);
    answer["error"] = json!(error);
    Ok(answer)
}
