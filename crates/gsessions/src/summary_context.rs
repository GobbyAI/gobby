//! The source of a session summary: transcript sections, stored records and Git state.

use std::io::{self, BufRead};
use std::path::Path;

use chrono::Utc;
use gobby_core::admission::py_strip;
use gobby_core::daemon_git::DaemonGit;
use gobby_core::domain_error::DomainError;
use gobby_core::json::{PYTHON, Style};
use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::SessionVariableError;
use gobby_tasks::session_refs::session_task_summaries;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_postgres::types::Json;
use uuid::Uuid;

use crate::analyzer::{HandoffContext, extract_handoff_context};
use crate::analyzer_turns::analyzer_turns;
use crate::injected_context::{strip_injected_context, strip_injected_value};
use crate::model::text_tail;
use crate::open_tool_errors::{OpenToolError, normalize_open_tool_error_records};
use crate::summary_format::{TRUNCATED, format_structured_context, format_turns_for_llm};
use crate::summary_git::{enrich_git_context, git_sections};
use crate::transcripts::last_messages::{
    is_codex_instruction_dump, last_messages, turns_since_clear,
};
use crate::transcripts::parser::{CliFormat, TranscriptParser, dump_json};
use crate::transcripts::protocol::TranscriptRecord;
use crate::transcripts::reader::cli_format;
use crate::variables::stored_or_default;

const SECTION_TURNS: usize = 80;
const SECTION_CHARS: usize = 24_000;
const LAST_PAIRS: usize = 2;
const TASK_CHARS: usize = 120;
const MEMORY_CHARS: usize = 200;

pub struct TranscriptSections {
    pub transcript_summary: String,
    pub last_messages: String,
}

/// What a summary is built from.
pub struct SummaryInput<'a> {
    pub session_id: Uuid,
    pub source: &'a str,
    pub records: &'a [Value],
    /// The transcript's first user text, when `records` does not reach back to the start.
    pub initial_goal: Option<&'a str>,
    pub workspace: &'a Path,
}

/// The handoff the records show, and the values the summary prompt is filled from.
pub struct SummarySource {
    pub handoff: HandoffContext,
    pub context: Value,
}

/// Build the summary's source from the session's records, the hub and the workspace.
pub async fn build_summary_context(
    pool: &Pool,
    git: &DaemonGit,
    input: SummaryInput<'_>,
) -> Result<SummarySource, DomainError> {
    let SummaryInput {
        session_id,
        source,
        records,
        initial_goal,
        workspace,
    } = input;
    let format = cli_format(source);
    let mut handoff = if format == CliFormat::Claude {
        extract_handoff_context(records, initial_goal)
    } else {
        extract_handoff_context(&analyzer_turns(format, records), initial_goal)
    };
    enrich_git_context(git, &mut handoff, workspace).await;
    let sections = transcript_sections(format, records);

    let open_errors = pool
        .transaction(None, async |tx| {
            stored_or_default(tx, session_id, "open_tool_errors").await
        })
        .await
        .map_err(|error: SessionVariableError| DomainError::internal(error))?;
    handoff.unresolved_errors = normalize_open_tool_error_records(&open_errors.unwrap_or_default())
        .iter()
        .map(OpenToolError::to_json)
        .collect();
    // As in Python, a section that cannot be read is empty.
    let claimed_tasks = claimed_tasks(pool, session_id).await.unwrap_or_default();
    let session_memories = session_memories(pool, session_id).await.unwrap_or_default();

    let git_state = git_sections(git, &mut handoff, workspace).await?;
    let structured_context = if handoff.files_modified.is_empty() {
        format_structured_context(&HandoffContext {
            git_commits: Vec::new(),
            ..handoff.clone()
        })
    } else {
        format_structured_context(&handoff)
    };
    let session_id = session_id.to_string();
    let context = json!({
        "transcript_summary": sections.transcript_summary,
        "last_messages": sections.last_messages,
        "git_status": git_state.status,
        "file_changes": git_state.file_changes,
        "git_diff_summary": git_state.diff_summary,
        "structured_context": structured_context,
        "claimed_tasks": claimed_tasks,
        "session_memories": session_memories,
        "external_id": &session_id[..12],
        "session_id": session_id,
        "session_source": source,
        "project_path": workspace.to_string_lossy(),
    });
    Ok(SummarySource { handoff, context })
}

/// The tasks linked to a session, or `None` when they cannot be read.
async fn claimed_tasks(pool: &Pool, session_id: Uuid) -> Option<String> {
    let client = pool.get().await.ok()?;
    let tasks = session_task_summaries(&**client, session_id).await.ok()?;
    let short = |id: Uuid| id.to_string()[..8].to_owned();
    let lines: Vec<_> = tasks
        .into_iter()
        .map(|task| {
            let reference = task
                .seq_num
                .map_or_else(|| short(task.id), |number| format!("#{number}"));
            let mut line = format!("- {reference} [{}] {}", task.state, task.title);
            if let Some(description) = task.description.filter(|text| !text.is_empty()) {
                let start: String = description.chars().take(TASK_CHARS).collect();
                line += &format!("\n  {}", start.replace('\n', " "));
                if description.chars().nth(TASK_CHARS).is_some() {
                    line += "...";
                }
            }
            if !task.blocked_by.is_empty() {
                let blockers: Vec<_> = task.blocked_by.into_iter().map(short).collect();
                line += &format!("\n  Blocked by: {}", blockers.join(", "));
            }
            line
        })
        .collect();
    Some(lines.join("\n"))
}

/// The newest memories a session stored, or `None` when they cannot be read.
async fn session_memories(pool: &Pool, session_id: Uuid) -> Option<String> {
    let client = pool.get().await.ok()?;
    let rows = client
        .query(
            "SELECT content, tags, memory_type
             FROM memories
             WHERE source_session_id = $1
             ORDER BY created_at DESC, id DESC
             LIMIT 20",
            &[&session_id],
        )
        .await
        .ok()?;
    let lines: Option<Vec<_>> = rows
        .iter()
        .map(|row| {
            let content: &str = row.try_get("content").ok()?;
            let tags: Option<Json<Vec<String>>> = row.try_get("tags").ok()?;
            let kind: &str = row.try_get("memory_type").ok()?;
            let content = py_strip(content);
            let mut line = format!("- [{kind}] ");
            if content.chars().nth(MEMORY_CHARS).is_some() {
                line.extend(content.chars().take(MEMORY_CHARS - 3));
                line += "...";
            } else {
                line += content;
            }
            let tags = tags.map_or_else(String::new, |Json(tags)| tags.join(", "));
            if !tags.is_empty() {
                line += &format!(" (tags: {tags})");
            }
            Some(line)
        })
        .collect();
    Some(lines?.join("\n"))
}

/// The first user text in the first `max_records` lines of a transcript.
pub fn first_user_goal(
    format: CliFormat,
    mut transcript: impl BufRead,
    max_records: usize,
) -> io::Result<Option<String>> {
    let mut parser = TranscriptParser::new(format, None, None, Utc::now);
    parser.start_positioned();
    let mut index = 0;
    let mut line = String::new();
    for line_no in 0..max_records {
        line.clear();
        if transcript.read_line(&mut line)? == 0 {
            break;
        }
        let event = parser.parse_positioned_line(&line, line_no, None, &mut index);
        let goal = event
            .iter()
            .flat_map(|event| &event.records)
            .find_map(|record| {
                let TranscriptRecord::Message(message) = record else {
                    return None;
                };
                if message.role != "user" || message.content_type != "text" {
                    return None;
                }
                let content = &message.content;
                let text = content.as_str().or_else(|| content["text"].as_str())?;
                Some(py_strip(text)).filter(|text| !text.is_empty())
            });
        if let Some(goal) = goal {
            return Ok(Some(goal.to_owned()));
        }
    }
    Ok(None)
}

/// The recent turns and last messages of a transcript, with each turn's role and text.
///
/// Python's `format_turns_for_llm` (`src/gobby/sessions/summary_formatting.py`) loses both for
/// most records. docs/port/record.md holds the difference under SES-3B.
pub fn transcript_sections(format: CliFormat, records: &[Value]) -> TranscriptSections {
    let mut turns = turns_since_clear(format, records);
    turns.iter_mut().for_each(strip_injected_value);
    if format == CliFormat::Codex {
        turns.retain(|turn| !is_codex_instruction_dump(turn));
    }
    if format != CliFormat::Claude {
        turns = analyzer_turns(format, &turns);
    }
    let recent = &turns[turns.len().saturating_sub(SECTION_TURNS)..];

    let mut last = last_messages(format, records, LAST_PAIRS);
    last.iter_mut().for_each(strip_injected_value);

    TranscriptSections {
        transcript_summary: cap(format_turns_for_llm(recent)),
        last_messages: format_turns_for_llm(&last),
    }
}

/// Cut `text` to the section limit, truncation marker included.
fn cap(text: String) -> String {
    if text.chars().nth(SECTION_CHARS).is_none() {
        return text;
    }
    let kept = SECTION_CHARS - TRUNCATED.chars().count();
    text.chars().take(kept).chain(TRUNCATED.chars()).collect()
}

/// SHA-256 of the summary's source, so an unchanged session is not summarized again.
pub fn source_context_hash(
    last_assistant_content: Option<&str>,
    prompt_template: &str,
    summary_context: &Value,
) -> String {
    let last = text_tail(last_assistant_content.unwrap_or_default());
    let payload = json!({
        "last_assistant_content": py_strip(&strip_injected_context(&last)),
        "prompt_template": prompt_template,
        "summary_context": summary_context,
    });
    let sorted = Style {
        sort_keys: true,
        ..PYTHON
    };
    format!("{:x}", Sha256::digest(dump_json(&payload, sorted)))
}
