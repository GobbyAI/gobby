//! The optional generate-summary request body `{notes, fallback, persist}`, which serves
//! what Python's `gobby sessions summarize` (`src/gobby/cli/sessions.py::summarize_session`)
//! did on its own: operator notes, the code-only summary when generation fails, and a run
//! that writes nothing to the database. Native extension, waiver
//! `sessions.http-generate-summary.cli-request-options`. A request without a body keeps
//! Python's route behavior.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use gobby_core::daemon_git::{DaemonGit, GitRequest};
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Map, Value, json};

use crate::analyzer::HandoffContext;
use crate::git_views::git_output;
use crate::model::SessionRow;
use crate::summaries::{
    CoreResult, SummaryDeps, SummaryWrite, handoff_context, write_expected_summary,
};
use crate::transcripts::parser::truthy;
use crate::transcripts::reader::cli_format;

/// The CLI's bound on each git call.
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
/// The recent activity lines the code-only summary keeps.
const RECENT_ACTIVITY: usize = 5;

/// The request body's options.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SummaryOptions {
    /// Operator notes appended under `## Notes`.
    pub(crate) notes: Option<String>,
    /// `fallback: "code"`: answer the code-only summary when generation fails.
    pub(crate) code_fallback: bool,
    /// `persist: false` leaves the session row unwritten.
    pub(crate) persist: bool,
}

/// The body's options, `None` for a request without a body, or FastAPI's list of errors.
pub(crate) fn summary_options(body: Value) -> Result<Option<SummaryOptions>, Vec<Value>> {
    let body = match body {
        Value::Null => return Ok(None),
        Value::Object(body) => body,
        other => {
            return Err(vec![field_error(
                "model_attributes_type",
                json!(["body"]),
                "Input should be a valid dictionary or object to extract fields from",
                &other,
            )]);
        }
    };
    let mut errors = Vec::new();
    let notes = match body.get("notes") {
        None | Some(Value::Null) => None,
        Some(Value::String(notes)) => Some(notes.clone()),
        Some(other) => {
            errors.push(field_error(
                "string_type",
                json!(["body", "notes"]),
                "Input should be a valid string",
                other,
            ));
            None
        }
    };
    let code_fallback = match body.get("fallback") {
        None | Some(Value::Null) => false,
        Some(Value::String(fallback)) if fallback == "code" => true,
        Some(other) => {
            let mut error = field_error(
                "literal_error",
                json!(["body", "fallback"]),
                "Input should be 'code'",
                other,
            );
            error["ctx"] = json!({"expected": "'code'"});
            errors.push(error);
            false
        }
    };
    let persist = match body.get("persist") {
        None => true,
        Some(Value::Bool(persist)) => *persist,
        Some(other) => {
            errors.push(field_error(
                "bool_type",
                json!(["body", "persist"]),
                "Input should be a valid boolean",
                other,
            ));
            true
        }
    };
    if errors.is_empty() {
        Ok(Some(SummaryOptions {
            notes,
            code_fallback,
            persist,
        }))
    } else {
        Err(errors)
    }
}

fn field_error(kind: &str, loc: Value, message: &str, input: &Value) -> Value {
    json!({"type": kind, "loc": loc, "msg": message, "input": input})
}

/// Python's `_append_summary_notes`.
pub(crate) fn append_notes(markdown: &str, notes: Option<&str>) -> String {
    match notes.map(str::trim).filter(|notes| !notes.is_empty()) {
        Some(notes) => format!("{}\n\n## Notes\n{notes}", markdown.trim_end()),
        None => markdown.to_owned(),
    }
}

/// The handoff context the CLI built beside generation: the analyzer's reading of the whole
/// transcript, with git status and the last ten commits from the session's checkout.
pub(crate) struct CodeContext {
    handoff: HandoffContext,
    workspace: PathBuf,
}

impl CodeContext {
    /// The facts the CLI printed after a run.
    pub(crate) fn facts(&self) -> Value {
        let handoff = &self.handoff;
        json!({
            "active_task": handoff.active_gobby_task.as_ref().is_some_and(truthy),
            "files_modified": handoff.files_modified.len(),
            "git_commits": handoff.git_commits.len(),
            "initial_goal": !handoff.initial_goal.is_empty(),
        })
    }

    /// The code-only summary, Python's `format_handoff_as_markdown`. Modified files are
    /// matched relative to the checkout, where the CLI used its own working directory.
    pub(crate) fn markdown(&self) -> String {
        code_summary_markdown(&self.handoff, &self.workspace)
    }
}

/// The CLI's context, or `None` where the CLI stopped before summarizing: no transcript
/// path, no transcript file, or an empty transcript.
pub(crate) async fn code_context(deps: &SummaryDeps, session: &SessionRow) -> Option<CodeContext> {
    let host = deps.transcripts.as_ref()?;
    let owned = host.owned(session.clone(), Some(&deps.config)).ok()?;
    let format = cli_format(&session.source);
    let (turns, path) = host
        .blocking(move || {
            let primary = owned.row.transcript_path.clone()?;
            let file = owned.confine(Path::new(&primary)).ok()?.open().ok()?;
            Some((transcript_turns(file), PathBuf::from(primary)))
        })
        .await
        .ok()??;
    if turns.is_empty() {
        return None;
    }
    let mut handoff = handoff_context(format, &turns);
    let mut workspace = path.parent().map(Path::to_path_buf).unwrap_or_default();
    if let Some(root) = checkout_root(&deps.pool, session).await
        && root.exists()
    {
        workspace = root;
    }
    let git = DaemonGit::new();
    if handoff.git_status.is_empty() {
        let status = git_output(
            git.run(GitRequest::new(
                &workspace,
                ["status", "--short"],
                GIT_TIMEOUT,
            ))
            .await,
        );
        handoff.git_status = status.map(|out| out.trim().to_owned()).unwrap_or_default();
    }
    let log = ["log", "--oneline", "-10", "--format=%H|%s"];
    if let Ok(log) = git_output(git.run(GitRequest::new(&workspace, log, GIT_TIMEOUT)).await) {
        let commits: Vec<Value> = log
            .trim()
            .split('\n')
            .filter_map(|line| line.split_once('|'))
            .map(|(hash, message)| json!({"hash": hash, "message": message}))
            .collect();
        if !commits.is_empty() {
            handoff.git_commits = commits;
        }
    }
    Some(CodeContext { handoff, workspace })
}

/// Every transcript line that decodes to an object; the CLI skipped the others.
fn transcript_turns(file: File) -> Vec<Value> {
    let mut turns = Vec::new();
    for line in BufReader::new(file).split(b'\n') {
        let Ok(line) = line else {
            break;
        };
        let Ok(text) = std::str::from_utf8(&line) else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        if let Ok(turn @ Value::Object(_)) = serde_json::from_str::<Value>(text) {
            turns.push(turn);
        }
    }
    turns
}

/// The session machine's checkout of the session's project, as the CLI's `require_root`.
async fn checkout_root(pool: &Pool, session: &SessionRow) -> Option<PathBuf> {
    let client = pool.get().await.ok()?;
    let project = session.project_id.to_string();
    let machine = session.machine_id.to_string();
    let root = gobby_tasks::git::require_root(&client, &project, &machine)
        .await
        .ok()?
        .ok()?;
    Some(PathBuf::from(root))
}

/// Python's `format_handoff_as_markdown`.
pub(crate) fn code_summary_markdown(context: &HandoffContext, cwd: &Path) -> String {
    let mut sections: Vec<String> = Vec::new();
    let task_state = context.active_gobby_task.as_ref().and_then(task_state);
    if let Some(task) = context
        .active_gobby_task
        .as_ref()
        .filter(|task| truthy(task))
    {
        sections.push(format!(
            "### Active Task\n**{}** ({})\nState: {}",
            text(task.get("title"), "Untitled"),
            text(task.get("id"), "unknown"),
            task_state.as_deref().unwrap_or("unknown"),
        ));
    }
    if let Some(worktree) = context
        .active_worktree
        .as_ref()
        .filter(|worktree| truthy(worktree))
    {
        let mut lines = vec![
            "### Worktree Context".to_owned(),
            format!(
                "- **Branch**: `{}`",
                text(worktree.get("branch_name"), "unknown")
            ),
            format!(
                "- **Path**: `{}`",
                text(worktree.get("worktree_path"), "unknown")
            ),
            format!(
                "- **Base**: `{}`",
                text(worktree.get("base_branch"), "main")
            ),
        ];
        if let Some(task) = worktree.get("task_id").filter(|task| truthy(task)) {
            lines.push(format!("- **Task**: {}", text(Some(task), "")));
        }
        sections.push(lines.join("\n"));
    }
    if !context.git_commits.is_empty() {
        let mut lines = vec!["### Commits This Session".to_owned()];
        for commit in &context.git_commits {
            let hash: String = text(commit.get("hash"), "").chars().take(7).collect();
            let message = text(commit.get("message"), "");
            let prefix = if hash.is_empty() {
                String::new()
            } else {
                format!("`{hash}` ")
            };
            lines.push(format!("- {prefix}{message}"));
        }
        sections.push(lines.join("\n"));
    }
    let status = &context.git_status;
    if !status.is_empty() {
        sections.push(format!("### Uncommitted Changes\n```\n{status}\n```"));
        let dirty: Vec<String> = context
            .files_modified
            .iter()
            .map(|path| relative_text(path, cwd))
            .filter(|path| status.lines().any(|line| ends_on_word(line, path)))
            .collect();
        if !dirty.is_empty() {
            let mut lines = vec!["### Files Being Modified".to_owned()];
            lines.extend(dirty.iter().map(|path| format!("- {path}")));
            sections.push(lines.join("\n"));
        }
    }
    if !context.initial_goal.is_empty()
        && matches!(task_state.as_deref(), None | Some("ready" | "in_progress"))
    {
        sections.push(format!("### Original Goal\n{}", context.initial_goal));
    }
    if !context.recent_activity.is_empty() {
        let mut lines = vec!["### Recent Activity".to_owned()];
        lines.extend(
            context
                .recent_activity
                .iter()
                .take(RECENT_ACTIVITY)
                .map(|activity| format!("- {activity}")),
        );
        sections.push(lines.join("\n"));
    }
    sections.join("\n\n")
}

/// Python's `_active_task_state`.
fn task_state(task: &Value) -> Option<String> {
    match task.get("state")? {
        Value::String(state) => Some(state.clone()),
        Value::Object(state) => Some(
            if truthy(state.get("is_closed").unwrap_or(&Value::Null)) {
                "closed"
            } else if truthy(state.get("is_escalated").unwrap_or(&Value::Null)) {
                "escalated"
            } else {
                "ready"
            }
            .to_owned(),
        ),
        _ => None,
    }
}

/// Python's `str()` of `dict.get(key, default)`.
fn text(value: Option<&Value>, default: &str) -> String {
    match value {
        None => default.to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) => "None".to_owned(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(other) => other.to_string(),
    }
}

/// `str(Path(path).relative_to(cwd))`, or the path itself outside `cwd`.
fn relative_text(path: &str, cwd: &Path) -> String {
    let normal = |path: &Path| -> Vec<String> {
        path.components()
            .filter(|component| !matches!(component, Component::CurDir))
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    let (path_parts, cwd_parts) = (normal(Path::new(path)), normal(cwd));
    match path_parts.strip_prefix(cwd_parts.as_slice()) {
        Some([]) => ".".to_owned(),
        Some(rest) => rest.join("/"),
        None => path.to_owned(),
    }
}

/// `re.search(rf"\b{re.escape(path)}$", line)` for one status line.
fn ends_on_word(line: &str, path: &str) -> bool {
    let Some(before) = line.strip_suffix(path) else {
        return false;
    };
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    word(before.chars().next_back()) != word(path.chars().next())
}

/// Where the final summary's text came from, which decides the row it follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FinalSource {
    /// The generation's markdown, which follows the generation's own snapshot.
    Generated,
    /// The code-only fallback, built from this request's snapshot.
    CodeOnly,
}

/// The one snapshot that guards the final write, never a mix of two: the generation's
/// snapshot (`CoreResult::snapshot`) for its markdown, or the snapshot the code-only
/// summary was built from. Generic so the choice is checked without a stored row.
pub(crate) fn final_guard<'a, R>(source: FinalSource, generation: &'a R, request: &'a R) -> &'a R {
    match source {
        FinalSource::Generated => generation,
        FinalSource::CodeOnly => request,
    }
}

/// Python's `update_summary` with markdown, as the CLI's `--output db|all` stored its final
/// summary: the operator's text, so the source hash is cleared. The write applies only while
/// the row still holds the snapshot `final_guard` picks, so a later summary or row update is
/// never overwritten. False when the row changed and nothing was written.
pub(crate) async fn store_final_summary(
    deps: &SummaryDeps,
    read: &SessionRow,
    core: &CoreResult,
    source: FinalSource,
    markdown: &str,
) -> Result<bool, TransactionError> {
    let expected = final_guard(source, &core.snapshot, read);
    let write = SummaryWrite {
        markdown,
        source_hash: None,
        generation_mode: "agent_authored",
    };
    let stored = write_expected_summary(&deps.pool, deps.sink.clone(), expected, write).await?;
    Ok(stored.is_some())
}

/// The body-request reply's additions: the warning and the CLI's facts.
pub(crate) fn reply_extras(
    reply: &mut Map<String, Value>,
    warning: Option<String>,
    code: Option<&CodeContext>,
    persisted: bool,
) {
    reply.insert("warning".into(), json!(warning));
    reply.insert(
        "handoff_context".into(),
        code.map_or(Value::Null, CodeContext::facts),
    );
    reply.insert("persisted".into(), json!(persisted));
}

#[cfg(test)]
#[path = "summary_options/tests.rs"]
mod tests;
