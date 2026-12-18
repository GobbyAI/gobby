//! Authored handoff content and its delivery receipts, ported from Python's
//! `sessions/handoff_records.py`.

use gobby_core::admission::py_strip;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::mutate::python_error_text;

const MAX_CONTENT_CHARS: usize = 10_000;

/// The list fields in stored and rendered order, with their headings.
const LISTS: [(&str, &str); 8] = [
    ("next_steps", "Next Steps"),
    ("what_was_accomplished", "What Was Accomplished"),
    ("key_decisions", "Key Decisions"),
    ("problems_encountered", "Problems Encountered"),
    ("what_didnt_work", "What Didn’t Work"),
    ("blockers", "Blockers"),
    ("notes", "Notes"),
    ("references", "References"),
];

/// A handoff operation that did not commit.
#[derive(Debug)]
pub(crate) enum HandoffError {
    /// A rule refused it, in Python's words.
    Refused(String),
    Storage(TransactionError),
}

impl From<TransactionError> for HandoffError {
    fn from(error: TransactionError) -> Self {
        Self::Storage(error)
    }
}

impl std::fmt::Display for HandoffError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(text) => f.write_str(text),
            Self::Storage(error) => f.write_str(&python_error_text(error)),
        }
    }
}

impl From<HandoffError> for DomainError {
    fn from(error: HandoffError) -> Self {
        match error {
            HandoffError::Refused(text) => Self::new(DomainErrorClass::Conflict, text),
            HandoffError::Storage(error) => Self::internal(error),
        }
    }
}

/// One finding the handing-off session placed on the found-work ladder.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct FoundWork {
    pub finding: String,
    pub disposition: String,
    #[serde(rename = "ref")]
    pub reference: String,
}

impl FoundWork {
    /// The valid entries of a marker's list.
    pub(crate) fn from_marker(value: Option<&Value>) -> Vec<Self> {
        let text = |item: &Value, field: &str| nonblank(item.get(field), field).ok();
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| {
                Some(Self {
                    finding: text(item, "finding")?,
                    disposition: text(item, "disposition")?,
                    reference: text(item, "ref")?,
                })
            })
            .collect()
    }
}

/// Normalized fields with their canonical Markdown.
pub(crate) struct HandoffPayload {
    current_state: String,
    /// In the order of `LISTS`.
    lists: [Vec<String>; 8],
    pub markdown: String,
    content_sha256: String,
    pub found_work: Vec<FoundWork>,
}

/// The stripped text, or Python's refusal of a field that holds none.
pub(crate) fn nonblank(value: Option<&Value>, field: &str) -> Result<String, String> {
    value
        .and_then(Value::as_str)
        .map(py_strip)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("{field} must be a nonblank string"))
}

impl HandoffPayload {
    /// Normalizes and renders the fields `field` reads. A missing or null list is empty.
    /// Found work renders as leading notes.
    pub(crate) fn build<'v>(
        field: impl Fn(&str) -> Option<&'v Value>,
        found_work: Vec<FoundWork>,
    ) -> Result<Self, String> {
        let current_state = nonblank(field("current_state"), "current_state")?;
        let mut lists: [Vec<String>; 8] = Default::default();
        for (entries, (name, _)) in lists.iter_mut().zip(LISTS) {
            if name == "notes" {
                entries.extend(found_work.iter().map(|work| {
                    format!(
                        "Found work: {} ({} {})",
                        work.finding, work.disposition, work.reference
                    )
                }));
            }
            let given = match field(name) {
                None | Some(Value::Null) => &[],
                Some(Value::Array(given)) => given.as_slice(),
                Some(_) => return Err(format!("{name} must be a list of nonblank strings")),
            };
            for item in given {
                let position = format!("{name}[{}]", entries.len());
                entries.push(nonblank(Some(item), &position)?);
            }
            if name == "next_steps" && entries.is_empty() {
                return Err("next_steps must contain at least one nonblank string".to_owned());
            }
        }
        // Deduplicated after every entry is checked, so a refusal names the given position.
        let mut unique = Vec::new();
        for reference in std::mem::take(&mut lists[7]) {
            if !unique.contains(&reference) {
                unique.push(reference);
            }
        }
        lists[7] = unique;

        let markdown = render(&current_state, &lists);
        let size = json_length(&markdown);
        if size > MAX_CONTENT_CHARS {
            return Err(format!(
                "Handoff is too large: {size} JSON-escaped characters; \
                 limit is {MAX_CONTENT_CHARS}, including rendered formatting. \
                 Remove cumulative history, copied reflections, and superseded detail. \
                 Keep readable current state, next actions, active constraints/blockers, \
                 relevant validation, and brief friction observations from this epoch. \
                 If necessary live working detail still cannot fit, create or update a Markdown \
                 session-notes file in your agent workspace and add its path to references. \
                 Move operator rulings and standing rules carried between epochs to that file. \
                 Do not shorten by deleting spaces or joining numbers to words. \
                 Do not move cumulative history into that file. Shorten the inline handoff and \
                 retry."
            ));
        }
        Ok(Self {
            current_state,
            lists,
            content_sha256: sha256_hex(&markdown),
            markdown,
            found_work,
        })
    }
}

fn render(current_state: &str, lists: &[Vec<String>; 8]) -> String {
    let mut markdown = format!("## Current State\n\n{current_state}");
    for (entries, (name, heading)) in lists.iter().zip(LISTS) {
        if entries.is_empty() {
            continue;
        }
        markdown.push_str(&format!("\n\n## {heading}\n"));
        for (index, entry) in entries.iter().enumerate() {
            if name == "next_steps" {
                markdown.push_str(&format!("\n{}. {entry}", index + 1));
            } else {
                markdown.push_str(&format!("\n- {entry}"));
            }
        }
    }
    markdown
}

/// The length of Python's `json.dumps(text)`, which escapes everything outside ASCII.
fn json_length(text: &str) -> usize {
    let escaped = |character: char| match character {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        ' '..='~' => 1,
        '\u{10000}'.. => 12,
        _ => 6,
    };
    2 + text.chars().map(escaped).sum::<usize>()
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Inserts one authored row and returns its ID.
pub(crate) async fn insert_record(
    tx: &Transaction<'_>,
    session_id: Uuid,
    payload: &HandoffPayload,
) -> Result<Uuid, TransactionError> {
    let id = Uuid::new_v4();
    let [
        steps,
        accomplished,
        decisions,
        problems,
        failed,
        blockers,
        notes,
        references,
    ] = payload.lists.each_ref().map(|entries| json!(entries));
    tx.execute(
        "INSERT INTO session_handoffs (
             id, session_id, payload_version, current_state, next_steps_json,
             what_was_accomplished_json, key_decisions_json, problems_encountered_json,
             what_didnt_work_json, blockers_json, notes_json, references_json,
             rendered_markdown, content_sha256, authored_at)
         VALUES ($1, $2, 1, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
        &[
            &id,
            &session_id,
            &payload.current_state,
            &steps,
            &accomplished,
            &decisions,
            &problems,
            &failed,
            &blockers,
            &notes,
            &references,
            &payload.markdown,
            &payload.content_sha256,
            &chrono::Utc::now(),
        ],
    )
    .await?;
    Ok(id)
}

/// Records that a compact delivered the handoff to `session_id`. A repeat of the same
/// receipt is accepted, and any other receipt for the handoff or the attempt is refused.
pub(crate) async fn insert_compact_receipt(
    tx: &Transaction<'_>,
    handoff_id: Uuid,
    attempt_id: &str,
    session_id: Uuid,
) -> Result<(), HandoffError> {
    let inserted = tx
        .execute(
            "INSERT INTO session_handoff_deliveries (
                 handoff_id, attempt_id, boundary_kind, continuation_session_id)
             VALUES ($1, $2, 'compact', $3) ON CONFLICT DO NOTHING",
            &[&handoff_id, &attempt_id, &session_id],
        )
        .await?;
    if inserted == 1 {
        return Ok(());
    }
    let same = tx
        .query_opt(
            "SELECT 1 FROM session_handoff_deliveries
             WHERE handoff_id = $1 AND attempt_id = $2 AND boundary_kind = 'compact'
               AND continuation_session_id = $3",
            &[&handoff_id, &attempt_id, &session_id],
        )
        .await?;
    same.map(|_| ()).ok_or_else(|| {
        HandoffError::Refused(
            "handoff delivery receipt conflicts with the staged attempt".to_owned(),
        )
    })
}

/// A child run's final handoff.
pub(crate) struct AgentEndHandoff {
    pub id: Uuid,
    pub session_id: Uuid,
    pub markdown: String,
}

/// Reads an agent run's current parent and its final handoff, without consuming it, in one
/// statement snapshot. The handoff is read only for a caller that is the run's current
/// parent, and only a handoff written by the run's current child counts. `None` means no
/// such run. A row whose Markdown or hash does not match its fields reads as no handoff.
pub(crate) async fn agent_end_handoff(
    pool: &Pool,
    agent_run_id: Uuid,
    caller: Uuid,
) -> Result<Option<(Uuid, Option<AgentEndHandoff>)>, TransactionError> {
    let attempt_id = agent_run_id.simple().to_string();
    let row = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query_opt(
                "SELECT r.parent_session_id, h.id, h.session_id, to_jsonb(h)
                 FROM agent_runs r
                 LEFT JOIN (session_handoff_deliveries d
                            JOIN session_handoffs h ON h.id = d.handoff_id)
                   ON d.attempt_id = $2 AND d.boundary_kind = 'agent_end'
                  AND h.session_id = r.child_session_id AND r.parent_session_id = $3
                 WHERE r.id = $1 LIMIT 1",
                &[&agent_run_id, &attempt_id, &caller],
            )
            .await
        })
        .await?;
    Ok(row.map(|row| {
        let handoff = match row.get::<_, Option<Value>>(3) {
            Some(Value::Object(stored)) => {
                verified_markdown(&stored).map(|markdown| AgentEndHandoff {
                    id: row.get(1),
                    session_id: row.get(2),
                    markdown,
                })
            }
            _ => None,
        };
        (row.get(0), handoff)
    }))
}

pub(crate) fn verified_markdown(stored: &Map<String, Value>) -> Option<String> {
    if stored.get("payload_version") != Some(&json!(1)) {
        return None;
    }
    let field = |name: &str| match name {
        "current_state" => stored.get(name),
        _ => stored.get(&format!("{name}_json")),
    };
    let payload = HandoffPayload::build(field, Vec::new()).ok()?;
    let matches = stored.get("rendered_markdown").and_then(Value::as_str)
        == Some(payload.markdown.as_str())
        && stored.get("content_sha256").and_then(Value::as_str)
            == Some(payload.content_sha256.as_str());
    matches.then_some(payload.markdown)
}
