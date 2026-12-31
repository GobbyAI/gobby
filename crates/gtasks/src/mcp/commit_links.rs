//! The dormant MCP binding for the commit-link tools: `link_commit`, `unlink_commit` and
//! `auto_link_commits` over [`crate::commits`].

use std::path::Path;
use std::sync::Arc;

use gobby_core::mcp::{ToolContext, ToolError, ToolFamily, ToolServer};
use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value, json};

use super::{
    Arguments, Fragment, Recorded, Slot, TASKS_DESCRIPTION, TASKS_SERVER, raised, scope, tool,
};
use crate::commits::{
    AutoLinkRequest, CommitError, LinkCommitRequest, UnlinkCommitRequest,
    auto_link_session_commits, link_task_commit, unlink_task_commit,
};

struct LinkCommit;

impl Recorded for LinkCommit {
    const NAME: &'static str = "LinkCommitArguments";
    const SCHEMA: &'static str = r##"{"type":"object","properties":{"task_id":{"type":"string","description":"Task reference: #N, N (seq_num), path (1.2.3), or UUID"},"commit_sha":{"type":"string","description":"Git commit SHA (short or full)"},"project_path":{"type":"string","description":"Repository path that contains the commit. Optional; defaults to the current task project repository."},"candidate":{"type":"boolean","description":"Declare the commit the candidate even when it changes only tests, such as a test-only repair of a bounce."}},"required":["task_id","commit_sha"]}"##;
}

struct UnlinkCommit;

impl Recorded for UnlinkCommit {
    const NAME: &'static str = "UnlinkCommitArguments";
    const SCHEMA: &'static str = r##"{"type":"object","properties":{"task_id":{"type":"string","description":"Task reference: #N, N (seq_num), path (1.2.3), or UUID"},"commit_sha":{"type":"string","description":"Git commit SHA to unlink"},"reason":{"type":"string","description":"Why the commit no longer belongs to this task"},"project_path":{"type":"string","description":"Repository path that contains the commit. Optional; defaults to the current task project repository."}},"required":["task_id","commit_sha","reason"]}"##;
}

struct AutoLinkCommits;

impl Recorded for AutoLinkCommits {
    const NAME: &'static str = "AutoLinkCommitsArguments";
    const SCHEMA: &'static str = r##"{"type":"object","properties":{"task_id":{"type":"string","description":"Filter to specific task (#N, N, path, or UUID). Optional.","default":null},"since":{"type":"string","description":"Git --since parameter (e.g., '1 week ago', '2024-01-01')","default":null},"project_path":{"type":"string","description":"Repository path to scan. Optional; defaults to the current task project repository.","default":null}}}"##;
}

pub(super) fn fragments(pool: Arc<Pool>, current_machine: String) -> Vec<Fragment> {
    vec![Fragment {
        slot: Slot::TasksCommits,
        family: Box::new(Candidate {
            pool,
            current_machine: current_machine.into(),
        }),
    }]
}

struct Candidate {
    pool: Arc<Pool>,
    current_machine: Arc<str>,
}

impl ToolFamily for Candidate {
    fn server(&self) -> ToolServer {
        let machine = Arc::clone(&self.current_machine);
        let link = tool(
            &self.pool,
            "link_commit",
            "Link a git commit to a task. NOTE: For closing tasks, prefer close_task(task_id, commit_sha='...') which links and closes in one call. Use link_commit only when you need to link without closing.",
            "Link a git commit to a task. Requires: task_id, commit_sha",
            move |pool, context, arguments| link(pool, Arc::clone(&machine), context, arguments),
        );
        let machine = Arc::clone(&self.current_machine);
        let unlink = tool(
            &self.pool,
            "unlink_commit",
            "Unlink a git commit from a task. Landed commits stay linked. The reason is recorded on the task's lifecycle with the caller as actor.",
            "Unlink a git commit from a task. Requires: task_id, commit_sha, reason",
            move |pool, context, arguments| unlink(pool, Arc::clone(&machine), context, arguments),
        );
        let machine = Arc::clone(&self.current_machine);
        let auto_link = tool(
            &self.pool,
            "auto_link_commits",
            "Auto-detect and link commits that mention task IDs in their messages. Supports patterns: [gt-xxxxx], gt-xxxxx:, Implements/Fixes/Closes gt-xxxxx.",
            "Auto-detect and link commits that mention task IDs in their messages.",
            move |pool, context, arguments| {
                auto_link(pool, Arc::clone(&machine), context, arguments)
            },
        );
        ToolServer::new(
            TASKS_SERVER,
            TASKS_DESCRIPTION,
            vec![link, unlink, auto_link],
        )
    }
}

async fn link(
    pool: Arc<Pool>,
    machine: Arc<str>,
    context: ToolContext,
    arguments: Arguments<LinkCommit>,
) -> Result<Value, ToolError> {
    let task_id = arguments.str("task_id").unwrap_or_default();
    let context = scope::with_task_project(&pool, context, task_id).await?;
    let request = LinkCommitRequest {
        task_id,
        commit_sha: arguments.str("commit_sha").unwrap_or_default(),
        candidate: arguments.bool("candidate").unwrap_or(false),
        project_path: given(&arguments, "project_path").map(Path::new),
        machine_id: &machine,
    };
    answer(link_task_commit(&pool, &context, &request).await)
}

async fn unlink(
    pool: Arc<Pool>,
    machine: Arc<str>,
    context: ToolContext,
    arguments: Arguments<UnlinkCommit>,
) -> Result<Value, ToolError> {
    let request = UnlinkCommitRequest {
        task_id: arguments.str("task_id").unwrap_or_default(),
        commit_sha: arguments.str("commit_sha").unwrap_or_default(),
        reason: arguments.str("reason").unwrap_or_default(),
        project_path: given(&arguments, "project_path").map(Path::new),
        machine_id: &machine,
    };
    answer(unlink_task_commit(&pool, &context, &request).await)
}

async fn auto_link(
    pool: Arc<Pool>,
    machine: Arc<str>,
    context: ToolContext,
    arguments: Arguments<AutoLinkCommits>,
) -> Result<Value, ToolError> {
    // A call that names no task gets no project here, so its project-wide scan stays refused.
    let task_id = given(&arguments, "task_id");
    let context = scope::with_task_project(&pool, context, task_id.unwrap_or_default()).await?;
    let request = AutoLinkRequest {
        session_id: context.session_id.as_deref().unwrap_or_default(),
        project_id: context.project_id.as_deref().unwrap_or_default(),
        machine_id: &machine,
        task_id,
        since: given(&arguments, "since"),
        cwd: given(&arguments, "project_path").map(Path::new),
    };
    let linked = auto_link_session_commits(&pool, &context, &request).await;
    answer(linked.map(|result| json!(result)))
}

/// Python reads an empty optional string as absent.
fn given<'a, R>(arguments: &'a Arguments<R>, key: &str) -> Option<&'a str> {
    arguments.str(key).filter(|value| !value.is_empty())
}

/// A claim refusal's details complete Python's `task_error` envelope; a machine ownership
/// refusal's are its whole answer, with their own `success`. Every other refusal and Git failure
/// is the flat `{"error"}`, except an unreadable history, which Python raises. A storage failure
/// can name the hub's endpoint, so neither its answer nor its log line quotes it.
fn answer(result: Result<Value, CommitError>) -> Result<Value, ToolError> {
    match result {
        Ok(value) => Ok(value),
        Err(CommitError::Database(_) | CommitError::Transaction(_)) => {
            tracing::warn!(target: "gobby.tasks", "commit link storage failed");
            Err(raised("Task storage is temporarily unavailable."))
        }
        Err(CommitError::History(message)) => Err(raised(message)),
        Err(CommitError::Refused {
            details: Some(Value::Object(details)),
            ..
        }) if details.contains_key("success") => Ok(Value::Object(details)),
        Err(CommitError::Refused {
            code,
            message,
            details: Some(Value::Object(details)),
        }) => {
            let mut envelope = Map::from_iter([
                ("success".to_owned(), json!(false)),
                ("status".to_owned(), json!("error")),
                ("error".to_owned(), json!(message)),
                ("error_code".to_owned(), json!(code)),
            ]);
            envelope.extend(details);
            Ok(Value::Object(envelope))
        }
        Err(CommitError::Refused { message, .. } | CommitError::Git(message)) => {
            Ok(json!({"error": message}))
        }
    }
}
