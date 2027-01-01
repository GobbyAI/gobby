//! The dormant MCP binding for the observed-files update.

use std::sync::Arc;

use gobby_core::daemon_git::DaemonGit;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use super::{
    Arguments, Fragment, Recorded, Slot, TASKS_DESCRIPTION, TASKS_SERVER, pool_failure, raised,
    scope, tool, write_failure,
};
use crate::git::ProjectCheckoutScope;
use crate::write::{WriteError, observed_files::update_observed_files};

struct UpdateObservedFiles;

impl Recorded for UpdateObservedFiles {
    const NAME: &'static str = "UpdateObservedFilesArguments";
    const SCHEMA: &'static str = r#"{"type":"object","properties":{"task_id":{"type":"string","description":"Task reference: #N, path, or UUID"},"require_commits":{"type":"boolean","description":"If true, fails if no linked commits are found","default":false}},"required":["task_id"]}"#;
}

pub(super) fn fragment(pool: Arc<Pool>, git: Arc<DaemonGit>, current_machine: String) -> Fragment {
    Fragment {
        slot: Slot::TasksAffectedFiles,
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
        let current_machine = Arc::clone(&self.current_machine);
        let update = tool(
            &self.pool,
            "update_observed_files",
            "Annotate a task's affected files from its linked commits. Runs git diff-tree on each commit to discover actually-changed files and stores them as 'observed' annotations for conflict detection.",
            "Annotate a task's affected files from its linked commits. Requires: task_id",
            move |pool, context, arguments| {
                update(
                    pool,
                    Arc::clone(&git),
                    Arc::clone(&current_machine),
                    context,
                    arguments,
                )
            },
        );
        ToolServer::new(TASKS_SERVER, TASKS_DESCRIPTION, vec![update])
    }
}

async fn update(
    pool: Arc<Pool>,
    git: Arc<DaemonGit>,
    current_machine: Arc<str>,
    context: ToolContext,
    arguments: Arguments<UpdateObservedFiles>,
) -> Result<Value, ToolError> {
    const UNVERIFIED: &str = "update_observed_files requires a verified local session";
    let reference = arguments.str("task_id").unwrap_or_default();
    let context = scope::with_task_project(&pool, context, reference).await?;
    let (session_id, project_id) = match &context.caller {
        Some(
            ToolCaller::Session {
                session_id,
                project_id,
                ..
            }
            | ToolCaller::Agent {
                session_id,
                project_id,
                ..
            },
        ) => {
            if context.session_id.as_deref() != Some(session_id.as_str())
                || context.project_id.as_deref() != Some(project_id.as_str())
            {
                return Err(raised(
                    "update_observed_files requires the verified local session and project",
                ));
            }
            (Some(session_id), project_id.as_str())
        }
        Some(ToolCaller::ApiKey { .. }) if context.session_id.is_none() => {
            let project = scope::context_project(&context).ok_or_else(|| raised(UNVERIFIED))?;
            (None, project)
        }
        _ => return Err(raised(UNVERIFIED)),
    };
    let (task_id, caller_machine) = {
        let client = pool.get().await.map_err(pool_failure)?;
        let task_id = match scope::task_id(&client, &context, reference, Some(project_id)).await? {
            Ok(id) => id,
            Err(error) => return Ok(json!({"error": format!("Invalid task_id: {error}")})),
        };
        // The context's machine is the dispatching daemon's own, so it says nothing about a
        // session; a call without one has only that machine. Python judges the session's
        // machine after the task reference.
        let machine = match session_id {
            Some(session_id) => client
                .query_opt(
                    "SELECT machine_id::text FROM sessions WHERE id = $1::text::uuid",
                    &[session_id],
                )
                .await
                .map_err(raised)?
                .map(|row| row.try_get::<_, Option<String>>(0))
                .transpose()
                .map_err(raised)?
                .flatten()
                .ok_or_else(|| {
                    raised(format!(
                        "session {session_id} has no machine_id for project checkout"
                    ))
                })?,
            None => context
                .machine_id
                .clone()
                .ok_or_else(|| raised(UNVERIFIED))?,
        };
        (task_id, machine)
    };
    if caller_machine != *current_machine {
        let caller = session_id.map_or_else(
            || "the call".to_owned(),
            |session_id| format!("session {session_id}"),
        );
        return Err(raised(format!(
            "{caller} belongs to machine {caller_machine}, not current machine {current_machine}"
        )));
    }
    let checkout = ProjectCheckoutScope {
        project_id,
        current_machine: &current_machine,
        caller_machine: Some(&caller_machine),
        project_path: None,
        any_registered_root: false,
    };
    let require_commits = arguments.bool("require_commits").unwrap_or(false);
    match update_observed_files(&pool, &git, &checkout, &task_id, require_commits).await {
        Ok(result) => Ok(result),
        Err(WriteError::NotFound(_)) => Ok(json!({
            "error": format!("Invalid task_id: Task {reference} not found in project")
        })),
        Err(error) => Err(write_failure(error)),
    }
}
