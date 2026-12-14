//! The one-line status a session shows about its work, ported from Python's
//! `set_status_line` tool and its storage write.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};
use uuid::Uuid;

use crate::events::StatusEffects;
use crate::mutate::{StatusSink, dispatch_after_commit};
use crate::refs::{SessionReference, resolve_session_ref};
use crate::store::session_row;

/// The `sessions.status_line` CHECK enforces the same cap.
const MAX_LENGTH: usize = 120;

pub enum TranscriptFlush {
    Flushed,
    Unregistered,
    Unavailable,
}

pub type TranscriptFlusher = dyn Fn(Uuid) -> BoxFut<'static, TranscriptFlush> + Send + Sync;

/// Set or clear the line for the verified gateway caller.
///
/// `target_ref` may name only the caller itself. The transcript is flushed first, so
/// assistant text written before this call cannot replace the new line afterwards.
pub async fn set_status_line(
    pool: &Pool,
    caller_session_id: Option<Uuid>,
    target_ref: Option<&str>,
    status_line: Option<&str>,
    flush_transcript: Option<&TranscriptFlusher>,
    sink: StatusSink,
) -> Result<Value, DomainError> {
    let Some(caller_id) = caller_session_id else {
        return Ok(caller_unknown());
    };
    let caller = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            let Some(caller) = session_row(tx, caller_id).await? else {
                return Ok(None);
            };
            let own = match target_ref {
                None => true,
                Some(target) => {
                    resolve_session_ref(tx, target, Some(caller.project_id)).await?
                        == SessionReference::Found(caller.id)
                }
            };
            Ok(Some((caller.project_id, own)))
        })
        .await
        .map_err(DomainError::internal)?;
    let Some((project_id, own)) = caller else {
        return Ok(caller_unknown());
    };
    if !own {
        return Ok(refused(
            "status_line_target_forbidden",
            "set_status_line can set only the calling session's own line.",
        ));
    }
    let text = normalized(status_line.unwrap_or_default());
    if text.chars().count() > MAX_LENGTH {
        return Ok(refused(
            "status_line_too_long",
            &format!("status_line must be at most {MAX_LENGTH} characters"),
        ));
    }
    let text = Some(text).filter(|text| !text.is_empty());
    if text.is_some()
        && let Some(flush) = flush_transcript
        && matches!(flush(caller_id).await, TranscriptFlush::Unavailable)
    {
        return Ok(refused(
            "status_line_transcript_unavailable",
            "Could not catch up the session transcript before setting its status line.",
        ));
    }

    let written = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            // updated_at stays: the line labels the work and is not activity.
            let written = tx
                .execute(
                    "UPDATE sessions SET status_line = $2 WHERE id = $1",
                    &[&caller_id, &text],
                )
                .await?;
            if written > 0 {
                let effects = StatusEffects {
                    session_id: caller_id,
                    project_id,
                    event: "session_updated",
                    transition: None,
                };
                dispatch_after_commit(tx, sink.clone(), effects);
            }
            Ok(written)
        })
        .await
        .map_err(DomainError::internal)?;
    if written == 0 {
        return Ok(refused(
            "status_line_caller_unknown",
            "The calling session's row was not found.",
        ));
    }
    Ok(json!({"success": true, "session_id": caller_id, "status_line": text}))
}

/// Whitespace collapsed to single spaces and unprintable characters dropped, so no control
/// byte reaches the terminal that draws the line.
fn normalized(status_line: &str) -> String {
    let printable: String = status_line
        .chars()
        .filter(|&c| is_py_space(c) || is_printable(c))
        .collect();
    printable
        .split(is_py_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Python's `str.isspace()`, which adds the four ASCII separators to Unicode whitespace.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python's `str.isprintable()` for a character that is not whitespace.
fn is_printable(c: char) -> bool {
    !matches!(
        c.general_category_group(),
        GeneralCategoryGroup::Other | GeneralCategoryGroup::Separator
    )
}

fn caller_unknown() -> Value {
    refused(
        "status_line_caller_unknown",
        "set_status_line needs a session context; no calling session resolved.",
    )
}

fn refused(error_code: &str, error: &str) -> Value {
    json!({"success": false, "error_code": error_code, "error": error})
}
