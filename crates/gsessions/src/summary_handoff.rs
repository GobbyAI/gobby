//! Archival summaries built from a delivered clear handoff, ported from Python's
//! `handoff_summary.py` and `handoff_records.latest_delivered_clear_handoff`.
//!
//! The authored handoff is the summary; bounded repository evidence is appended to it. Each
//! evidence section that cannot be read renders empty, as in Python.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::daemon_git::{DaemonGit, GitRequest};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_tasks::session_refs::{HandoffTaskLink, handoff_task_links};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::git_views::git_output;
use crate::handoff_records::verified_markdown;
use crate::model::SessionRow;
use crate::open_tool_errors::{OpenToolError, normalize_open_tool_error_records};
use crate::summary_format::format_unresolved_errors;
use crate::variables::stored_or_default;

const TERMINAL_TASK_ACTIONS: [&str; 4] = ["closed", "escalated", "needs_review", "review_approved"];
const STATUS_TIMEOUT: Duration = Duration::from_secs(5);

/// The newest clear-delivered handoff of a session whose stored payload verifies.
pub(crate) struct DeliveredHandoff {
    pub(crate) id: Uuid,
    pub(crate) markdown: String,
    pub(crate) content_sha256: String,
    pub(crate) authored_at: DateTime<Utc>,
}

impl DeliveredHandoff {
    /// Python's `handoff_summary_source_hash`: the handoff is immutable, so its id and digest
    /// name the summary source.
    pub(crate) fn source_hash(&self) -> String {
        let payload = format!(
            "session-handoff-summary-v1\0{}\0{}",
            self.id, self.content_sha256
        );
        format!("{:x}", Sha256::digest(payload.as_bytes()))
    }
}

/// The handoff with its evidence appended, and the facts the response reports.
pub(crate) struct HandoffSummary {
    pub(crate) markdown: String,
    pub(crate) source_hash: String,
    pub(crate) context_summary: Value,
}

/// The newest delivered clear handoff of `session_id`; `None` when there is none or its
/// stored payload does not verify.
pub(crate) async fn latest_delivered_clear_handoff(
    pool: &Pool,
    session_id: Uuid,
) -> Result<Option<DeliveredHandoff>, TransactionError> {
    let row = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query_opt(
                "SELECT h.id, h.content_sha256, h.authored_at, to_jsonb(h)
                 FROM session_handoffs AS h
                 JOIN session_handoff_deliveries AS d ON d.handoff_id = h.id
                 WHERE h.session_id = $1 AND d.boundary_kind = 'clear'
                 ORDER BY d.delivered_at DESC, h.id DESC
                 LIMIT 1",
                &[&session_id],
            )
            .await
        })
        .await?;
    Ok(row.and_then(|row| {
        let Value::Object(stored) = row.get::<_, Value>(3) else {
            return None;
        };
        Some(DeliveredHandoff {
            id: row.get(0),
            content_sha256: row.get(1),
            authored_at: row.get(2),
            markdown: verified_markdown(&stored)?,
        })
    }))
}

/// Append the bounded repository evidence to the authored handoff.
///
/// `transcript_commits` are the commit hashes the session's transcript shows, and
/// `workspace` is where the edited files' Git status is read.
pub(crate) async fn build_handoff_summary(
    pool: &Pool,
    git: &DaemonGit,
    session: &SessionRow,
    handoff: &DeliveredHandoff,
    transcript_commits: Vec<String>,
    workspace: &Path,
) -> HandoffSummary {
    let evidence = task_evidence(pool, session.id, handoff.authored_at)
        .await
        .unwrap_or_default();
    let commits = ordered_unique(evidence.commit_shas.into_iter().chain(transcript_commits));
    let paths = session_file_paths(pool, session.id)
        .await
        .unwrap_or_default();
    let statuses = match file_statuses(git, workspace, &paths).await {
        Some(statuses) => statuses,
        None => paths
            .iter()
            .map(|path| (path.clone(), "unknown".to_owned()))
            .collect(),
    };
    let open_errors = open_tool_errors(pool, session.id).await.unwrap_or_default();

    let sections = [
        section("Active Task", evidence.active_task_line.iter().cloned()),
        section("Commits", commits.iter().map(|sha| format!("`{sha}`"))),
        section(
            "Files Changed",
            statuses
                .iter()
                .map(|(path, status)| format!("`{status}` `{path}`")),
        ),
        error_section(&open_errors),
    ];
    HandoffSummary {
        markdown: format!("{}\n\n{}", handoff.markdown, sections.join("\n\n")),
        source_hash: handoff.source_hash(),
        context_summary: json!({
            "has_active_task": evidence.active_task_id.is_some(),
            "files_modified_count": paths.len(),
            "git_commits_count": commits.len(),
            "has_initial_goal": false,
        }),
    }
}

/// Python's `find_current_handoff_summary`: the stored summary already is this handoff's.
pub(crate) fn is_current_handoff_summary(
    session: &SessionRow,
    source_hash: &str,
    markdown: &str,
) -> bool {
    session.summary_source_context_hash.as_deref() == Some(source_hash)
        && session.summary_generation_mode.as_deref() == Some("agent_authored")
        && session.summary_markdown.as_deref() == Some(markdown)
        && crate::summary_validity::is_summary_markdown_valid(markdown)
}

/// Commit hashes Python accepts: 7 to 64 lowercase hex digits.
pub(crate) fn is_commit_sha(value: &str) -> bool {
    (7..=64).contains(&value.len())
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Default)]
struct TaskEvidence {
    active_task_id: Option<Uuid>,
    active_task_line: Option<String>,
    commit_shas: Vec<String>,
}

async fn task_evidence(
    pool: &Pool,
    session_id: Uuid,
    authored_at: DateTime<Utc>,
) -> Option<TaskEvidence> {
    let client = pool.get().await.ok()?;
    let links = handoff_task_links(&**client, session_id, authored_at)
        .await
        .ok()?;
    Some(evidence_from_links(&links))
}

fn evidence_from_links(links: &[HandoffTaskLink]) -> TaskEvidence {
    let mut actions: BTreeMap<Uuid, Vec<&str>> = BTreeMap::new();
    let mut details: BTreeMap<Uuid, (Option<i32>, &str)> = BTreeMap::new();
    let mut commit_shas = Vec::new();
    for link in links {
        actions.entry(link.task_id).or_default().push(&link.action);
        details.insert(link.task_id, (link.seq_num, &link.title));
        commit_shas.extend(decode_commit_shas(link.commits.as_ref()));
    }
    let active_task_id = links
        .iter()
        .filter(|link| link.action == "claimed")
        .filter(|link| {
            !actions[&link.task_id]
                .iter()
                .any(|action| TERMINAL_TASK_ACTIONS.contains(action))
        })
        .max_by_key(|link| (link.created_at, link.link_id, link.task_id.to_string()))
        .map(|link| link.task_id);
    let active_task_line = active_task_id.map(|id| {
        let (seq_num, title) = details[&id];
        let reference = match seq_num {
            Some(seq) => format!("#{seq}"),
            None => id.to_string()[..8].to_owned(),
        };
        format!("{reference} [in_progress] {title}")
    });
    TaskEvidence {
        active_task_id,
        active_task_line,
        commit_shas: ordered_unique(commit_shas),
    }
}

fn decode_commit_shas(raw: Option<&Value>) -> Vec<String> {
    let decoded;
    let values = match raw {
        Some(Value::String(text)) => {
            decoded = serde_json::from_str::<Value>(text).ok();
            decoded.as_ref()
        }
        other => other,
    };
    values
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .filter(|value| is_commit_sha(value))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The edited files the session's variables record, normalized and in first-seen order.
async fn session_file_paths(pool: &Pool, session_id: Uuid) -> Option<Vec<String>> {
    let values = pool
        .transaction(None, async |tx| {
            stored_or_default(tx, session_id, "session_edited_files").await
        })
        .await
        .ok()?;
    let values = match values {
        None => return Some(Vec::new()),
        Some(Value::Array(values)) => values,
        Some(_) => return None,
    };
    Some(ordered_unique(
        values.iter().filter_map(normalize_edited_path),
    ))
}

/// A relative POSIX path inside the workspace, or `None` for one that leaves it.
fn normalize_edited_path(value: &Value) -> Option<String> {
    let value = value.as_str().filter(|value| !value.is_empty())?;
    let path = posix_normpath(&value.replace('\\', "/"));
    if path == ".." || path.starts_with("../") || path.starts_with('/') {
        return None;
    }
    Some(path)
}

fn posix_normpath(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            ".." if absolute => {}
            part => parts.push(part),
        }
    }
    let joined = parts.join("/");
    match (absolute, joined.is_empty()) {
        (true, _) => format!("/{joined}"),
        (false, true) => ".".into(),
        (false, false) => joined,
    }
}

/// The porcelain status of each path, "clean" when Git reports none. `None` when Git cannot
/// answer, so every path reads as unknown.
async fn file_statuses(
    git: &DaemonGit,
    workspace: &Path,
    paths: &[String],
) -> Option<Vec<(String, String)>> {
    if paths.is_empty() {
        return Some(Vec::new());
    }
    let args = ["status", "--porcelain=v1", "-z", "--"]
        .into_iter()
        .chain(paths.iter().map(String::as_str));
    let output = git_output(
        git.run(GitRequest::new(workspace, args, STATUS_TIMEOUT))
            .await,
    )
    .ok()?;
    let mut statuses: BTreeMap<&str, String> = BTreeMap::new();
    let mut records = output.split_terminator('\0');
    while let Some(record) = records.next() {
        let (Some(code), Some(path)) = (record.get(..2), record.get(3..)) else {
            continue;
        };
        let original = if code.starts_with(['R', 'C']) {
            records.next()
        } else {
            None
        };
        let status = match code.trim() {
            "" => "changed".to_owned(),
            code => code.to_owned(),
        };
        for named in [Some(path), original].into_iter().flatten() {
            if let Some(known) = paths.iter().find(|known| known.as_str() == named) {
                statuses.insert(known, status.clone());
            }
        }
    }
    Some(
        paths
            .iter()
            .map(|path| {
                let status = statuses
                    .get(path.as_str())
                    .cloned()
                    .unwrap_or_else(|| "clean".to_owned());
                (path.clone(), status)
            })
            .collect(),
    )
}

async fn open_tool_errors(pool: &Pool, session_id: Uuid) -> Option<Vec<Value>> {
    let stored = pool
        .transaction(None, async |tx| {
            stored_or_default(tx, session_id, "open_tool_errors").await
        })
        .await
        .ok()?;
    Some(
        normalize_open_tool_error_records(&stored.unwrap_or_default())
            .iter()
            .map(OpenToolError::to_json)
            .collect(),
    )
}

fn section(title: &str, values: impl Iterator<Item = String>) -> String {
    let lines: Vec<String> = values
        .filter(|value| !value.is_empty())
        .map(|value| format!("- {value}"))
        .collect();
    let body = if lines.is_empty() {
        "None.".to_owned()
    } else {
        lines.join("\n")
    };
    format!("## {title}\n\n{body}")
}

fn error_section(records: &[Value]) -> String {
    let rendered = format_unresolved_errors(records);
    let body = if rendered.is_empty() {
        "None.".to_owned()
    } else {
        rendered
            .strip_prefix("Unresolved Tool Errors:\n")
            .unwrap_or(&rendered)
            .to_owned()
    };
    format!("## Unresolved Errors\n\n{body}")
}

fn ordered_unique(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = Vec::new();
    for value in values {
        if !seen.contains(&value) {
            seen.push(value);
        }
    }
    seen
}
