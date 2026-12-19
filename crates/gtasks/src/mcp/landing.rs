//! The dormant `gobby-tasks-ops` `set_landing_freeze` (`mcp_proxy/tools/tasks/_landing.py:27-170`).
//!
//! The stored freeze, the claim that binds it and the write are judged under one hold of Python's
//! landing lock, on the connection that holds it. Native only: the calling session is the verified
//! caller, as the commit tools take it, where Python reads its request context.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::admission::py_strip;
use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use gobby_core::mcp::{ToolContext, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::{DedicatedSession, Pool};
use serde_json::{Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

use super::{Arguments, Fragment, OPS_DESCRIPTION, OPS_SERVER, Slot, raised, recorded, tool};
use crate::commits::{CommitError, Verified, session_provenance, verified};
use crate::git::require_root;
use crate::landing_freeze::{FreezeRequest, LandingFreeze, freeze_path, read_freeze, write_freeze};
use crate::lifecycle::{Caller, resolve_lifecycle_task};
use crate::targets::CheckoutRefusal;

const TOOL: &str = "set_landing_freeze";
/// `DaemonGit.run`'s default deadline.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// `advisory_lock`'s pause between tries.
const LOCK_RETRY: Duration = Duration::from_millis(50);

recorded!(SetLandingFreeze, SET_LANDING_FREEZE_SCHEMA);

const SET_LANDING_FREEZE_DESCRIPTION: &str = "Set or clear the landing freeze for the calling session's project. A landing freeze refuses new landings; an already-landed candidate still reports landed. Setting it (on=true) requires a non-empty reason. With task_id the freeze binds to that task: its claim holder alone may change it or land new candidates while it is set. The state, the setting or clearing session and the time are stored at <git-common-dir>/gobby/landing-freeze.json.";
const SET_LANDING_FREEZE_BRIEF: &str =
    "Set or clear the landing freeze for the calling session's project. Requires: on, reason";
const SET_LANDING_FREEZE_SCHEMA: &str = r#"{"type":"object","properties":{"on":{"type":"boolean","description":"true sets the freeze, false clears it"},"reason":{"type":"string","description":"Why the freeze is set or cleared"},"task_id":{"type":"string","description":"Task reference or UUID to bind the freeze to (on=true only). The caller must hold that task's claim."}},"required":["on","reason"]}"#;

pub(super) fn fragment(pool: Arc<Pool>, git: Arc<DaemonGit>, current_machine: String) -> Fragment {
    Fragment {
        slot: Slot::OpsLanding,
        family: Box::new(Candidate {
            pool,
            git,
            current_machine: current_machine.into(),
        }),
    }
}

struct Candidate {
    pool: Arc<Pool>,
    git: Arc<DaemonGit>,
    current_machine: Arc<str>,
}

impl ToolFamily for Candidate {
    fn server(&self) -> ToolServer {
        let git = Arc::clone(&self.git);
        let machine = Arc::clone(&self.current_machine);
        let freeze = tool::<SetLandingFreeze, _, _>(
            &self.pool,
            TOOL,
            SET_LANDING_FREEZE_DESCRIPTION,
            SET_LANDING_FREEZE_BRIEF,
            move |pool, context, arguments| {
                set_landing_freeze(
                    pool,
                    Arc::clone(&git),
                    Arc::clone(&machine),
                    context,
                    arguments,
                )
            },
        );
        ToolServer::new(OPS_SERVER, OPS_DESCRIPTION, vec![freeze])
    }
}

/// A freeze change whose caller and checkout are settled.
struct Change {
    caller: Caller,
    common: PathBuf,
    on: bool,
    reason: String,
    task: Option<String>,
}

async fn set_landing_freeze(
    pool: Arc<Pool>,
    git: Arc<DaemonGit>,
    machine: Arc<str>,
    context: ToolContext,
    arguments: Arguments<SetLandingFreeze>,
) -> Result<Value, ToolError> {
    let Ok(Verified::Session { session, project }) = verified(&context, TOOL) else {
        return Ok(refusal("set_landing_freeze requires a calling session"));
    };
    let on = arguments.bool("on").unwrap_or_default();
    let reason = py_strip(arguments.str("reason").unwrap_or_default());
    let task = arguments.str("task_id");
    if on && reason.is_empty() {
        return Ok(refusal("Setting the landing freeze requires a reason"));
    }
    if task.is_some() && !on {
        return Ok(refusal("task_id binds the freeze only with on=true"));
    }

    // Returned to the pool before Git runs and the lock is waited for.
    let client = pool.get().await.map_err(unavailable)?;
    let owner = match session_provenance(&client, &context, session, project, TOOL).await {
        Ok(owner) => owner,
        Err(CommitError::Refused { message, .. }) => return Ok(refusal(&message)),
        Err(error) => return Err(unavailable(error)),
    };
    if owner != *machine {
        let refused = CheckoutRefusal::MachineMismatch {
            project: project.to_owned(),
            owner,
            current: machine.to_string(),
        };
        return Ok(refused.answer());
    }
    let root = match require_root(&client, project, &machine)
        .await
        .map_err(unavailable)?
    {
        Ok(root) => root,
        Err(error) => {
            return Ok(CheckoutRefusal::Unresolved(error.message(project, &machine)).answer());
        }
    };
    drop(client);
    let common = match common_dir(&git, &root).await {
        Ok(common) => common,
        Err(detail) => {
            return Ok(refusal(&format!(
                "Cannot resolve the git common dir of {root}: {detail}"
            )));
        }
    };

    let change = Change {
        // Each matched a stored UUID.
        caller: Caller {
            session: Uuid::parse_str(session).map_err(raised)?,
            project: Uuid::parse_str(project).map_err(raised)?,
            machine: Uuid::parse_str(&machine).map_err(raised)?,
        },
        common,
        on,
        reason: reason.to_owned(),
        task: task.map(str::to_owned),
    };
    let key = format!("main_checkout_landing:{project}");
    let lock = landing_lock(&pool, &key).await?;
    // Its own task: a cancelled call must not free the lock while a write is under way.
    let changed = tokio::spawn(async move {
        let answer = change_freeze(lock.client(), change).await;
        // The drop frees the lock too, but only once the server sees the connection close.
        let _ = lock.session_unlock(&key).await;
        answer
    });
    changed.await.map_err(unfinished)?
}

/// Waits for the landing lock as Python does, without a limit. No connection is held between
/// tries, so waiting calls cannot use up the pool.
async fn landing_lock(pool: &Pool, key: &str) -> Result<DedicatedSession, ToolError> {
    loop {
        if let Some(lock) = pool
            .try_locked_dedicated_session(key)
            .await
            .map_err(unavailable)?
        {
            return Ok(lock);
        }
        tokio::time::sleep(LOCK_RETRY).await;
    }
}

/// `_change_landing_freeze`: `client` holds the landing lock.
async fn change_freeze(client: &Client, change: Change) -> Result<Value, ToolError> {
    let Change {
        caller,
        common,
        on,
        reason,
        task,
    } = change;
    let path = common.clone();
    let stored = tokio::task::spawn_blocking(move || read_freeze(&path))
        .await
        .map_err(unfinished)?;
    let bound = stored.task_id.filter(|_| stored.on);
    if let Some(bound) = &bound
        && !holds_claim(client, bound, caller.session).await?
    {
        return Ok(json!({
            "success": false,
            "error_code": "landing_freeze_bound",
            "task_id": bound,
            "error": format!(
                "The landing freeze is bound to task {bound}; only its claim holder may change \
                 it. An operator clears it from the checkout with `gobby rollback hold clear`"
            ),
        }));
    }
    let task_id = match task {
        // A re-set by the holder without a task keeps the stored binding.
        None => bound.filter(|_| on),
        Some(reference) => {
            let task = match resolve_lifecycle_task(client, &reference, &caller)
                .await
                .map_err(unavailable)?
            {
                Ok(task) => task,
                Err(error) => return Ok(refusal(&error)),
            };
            if task.claimed_by != Some(caller.session) {
                return Ok(json!({
                    "success": false,
                    "error_code": "landing_freeze_claim_required",
                    "error": format!(
                        "Binding the landing freeze to task {} requires its claim",
                        task.id
                    ),
                }));
            }
            Some(task.id.to_string())
        }
    };
    let path = freeze_path(&common);
    let written = tokio::task::spawn_blocking(move || {
        write_freeze(
            &common,
            FreezeRequest {
                on,
                reason: &reason,
                session_id: &caller.session.to_string(),
                task_id: task_id.as_deref(),
            },
        )
    })
    .await
    .map_err(unfinished)?;
    Ok(match written {
        Ok(freeze) => answer(&freeze, &path),
        Err(error) => refusal(&format!("Cannot write the landing freeze: {error}")),
    })
}

/// `holds_task_claim`: a stored task that is no UUID, or no longer exists, has no holder.
async fn holds_claim(client: &Client, task: &str, session: Uuid) -> Result<bool, ToolError> {
    let Ok(task) = Uuid::parse_str(task) else {
        return Ok(false);
    };
    let held = client
        .query_opt(
            "SELECT 1 FROM tasks WHERE id = $1 AND claimed_by_session_id = $2",
            &[&task, &session],
        )
        .await
        .map_err(unavailable)?;
    Ok(held.is_some())
}

/// The Git common directory of the checkout at `root`, or Python's detail of why not.
async fn common_dir(git: &DaemonGit, root: &str) -> Result<PathBuf, String> {
    let request = GitRequest::new(
        root,
        ["rev-parse", "--path-format=absolute", "--git-common-dir"],
        GIT_TIMEOUT,
    );
    let (stderr, status) = match git.run(request).await {
        GitOutcome::Exited {
            code: 0,
            stdout,
            stderr,
        } => {
            let path = String::from_utf8(stdout).map_err(|_| "the path is not UTF-8".to_owned())?;
            let path = py_strip(&path);
            if !path.is_empty() {
                return Ok(PathBuf::from(path));
            }
            (String::from_utf8_lossy(&stderr).into_owned(), "ok")
        }
        GitOutcome::Exited { stderr, .. } => {
            (String::from_utf8_lossy(&stderr).into_owned(), "failed")
        }
        GitOutcome::SpawnFailed(failure) => (failure.to_string(), "failed"),
        GitOutcome::TimedOut { stderr, .. } => (stderr, "timeout"),
    };
    let detail = py_strip(&stderr);
    Err(if detail.is_empty() { status } else { detail }.to_owned())
}

fn refusal(error: &str) -> Value {
    json!({"success": false, "error": error})
}

fn answer(freeze: &LandingFreeze, path: &Path) -> Value {
    json!({
        "success": true,
        "freeze": {
            "on": freeze.on,
            "reason": freeze.reason,
            "set_by_session_id": freeze.set_by_session_id,
            "set_at": freeze.set_at,
            "task_id": freeze.task_id,
        },
        "path": path,
    })
}

/// A storage failure can name the hub's endpoint, so neither the answer nor the log quotes it.
fn unavailable<E>(_error: E) -> ToolError {
    tracing::warn!(target: "gobby.tasks", "landing freeze storage failed");
    raised("Task storage is temporarily unavailable.")
}

fn unfinished(_error: tokio::task::JoinError) -> ToolError {
    raised("The landing freeze change did not finish.")
}
