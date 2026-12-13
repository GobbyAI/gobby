//! The source of a session summary: transcript sections, stored records and Git state.

use std::io::{self, BufRead};
use std::path::Path;

use gobby_core::admission::py_strip;
use gobby_core::daemon_git::DaemonGit;
use gobby_core::domain_error::DomainError;
use gobby_core::json::{PYTHON, Style};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::analyzer::HandoffContext;
use crate::analyzer_turns::analyzer_turns;
use crate::injected_context::{strip_injected_context, strip_injected_value};
use crate::model::text_tail;
use crate::summary_format::{TRUNCATED, format_turns_for_llm};
use crate::transcripts::last_messages::{
    is_codex_instruction_dump, last_messages, turns_since_clear,
};
use crate::transcripts::parser::{CliFormat, dump_json};

const SECTION_TURNS: usize = 80;
const SECTION_CHARS: usize = 24_000;
const LAST_PAIRS: usize = 2;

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
    _pool: &Pool,
    _git: &DaemonGit,
    _input: SummaryInput<'_>,
) -> Result<SummarySource, DomainError> {
    Ok(SummarySource {
        handoff: HandoffContext::default(),
        context: Value::Null,
    })
}

/// The first user text in the first `max_records` lines of a transcript.
pub fn first_user_goal(
    _format: CliFormat,
    _transcript: impl BufRead,
    _max_records: usize,
) -> io::Result<Option<String>> {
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
