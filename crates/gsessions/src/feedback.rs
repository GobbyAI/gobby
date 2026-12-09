//! Structured feedback about Gobby itself, ported from Python's `feedback` tool in
//! `mcp_proxy/tools/sessions/_handoff.py` and its rules in `sessions/handoff.py`.

use chrono::Utc;
use gobby_core::admission::py_strip;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::{SessionVariableError, mutate_in};
use gobby_tasks::refs::{ScopedRefResolution, resolve_task_reference};
use schemars::Schema;
use serde::Deserialize;
use serde_json::{Value, json};
use unicode_properties::{GeneralCategory, UnicodeGeneralCategory};
use uuid::Uuid;

const EPOCH_SUBMITTED: &str = "_gobby_feedback_epoch_submitted";
const KINDS: [&str; 7] = [
    "friction",
    "bug",
    "noise",
    "surprise",
    "missing-affordance",
    "useful",
    "other",
];
const FREQUENCIES: [&str; 3] = ["once", "repeated", "always"];
const DISPOSITIONS: [&str; 5] = ["worked-around", "filed-task", "fixed", "escalated", "noted"];
const SURFACES: [&str; 13] = [
    "rule", "hook", "skill", "workflow", "agent", "pipeline", "prompt", "cli", "binary", "daemon",
    "ui", "docs", "config",
];
const REPOSITORY_PREFIXES: [&str; 4] = ["src/gobby/", "crates/", "web/src/", "docs/"];
const RUNG_THREE_LABELS: [&str; 3] = ["needs-decision", "needs-planning", "clean-window"];

/// Whether session `$2` created task `$1` and the task carries a label of `$3`.
const FILED: &str = r"
    SELECT COALESCE(created_in_session_id = $2 AND labels ?| $3, FALSE) FROM tasks WHERE id = $1";

/// Whether session `$2`, or a session spawned below it to depth 5, ever claimed task `$1` or
/// closed it.
const OWNED: &str = r"
    WITH RECURSIVE owners(session_id, depth) AS (
        SELECT $2::uuid, 0
        UNION
        SELECT runs.child_session_id, owners.depth + 1
        FROM agent_runs runs JOIN owners ON runs.parent_session_id = owners.session_id
        WHERE owners.depth < 5 AND runs.child_session_id IS NOT NULL
    )
    SELECT EXISTS (
        SELECT 1 FROM owners
        WHERE session_id IN (t.claimed_by_session_id, t.closed_in_session_id)
           OR EXISTS (SELECT 1 FROM session_tasks st
                      WHERE st.task_id = t.id AND st.action = 'claimed'
                        AND st.session_id = owners.session_id))
    FROM tasks t WHERE t.id = $1";

/// One entry that passed the published schema, so `kind`, `frequency` and `disposition` hold
/// listed values.
#[derive(Deserialize)]
pub(crate) struct Observation {
    source: String,
    kind: String,
    kind_other_label: Option<String>,
    evidence: String,
    impact: String,
    frequency: String,
    suggestion: Option<String>,
    disposition: Option<String>,
}

pub(crate) enum Invalid {
    /// The submission breaks a rule, in Python's words.
    Refused(String),
    Failed(DomainError),
}

impl From<String> for Invalid {
    fn from(refusal: String) -> Self {
        Self::Refused(refusal)
    }
}

/// Stores every observation and marks the session's feedback epoch, or stores nothing. The
/// answer is Python's tool result, refusals included.
pub(crate) async fn submit(
    pool: &Pool,
    session_id: Uuid,
    mut observations: Vec<Observation>,
) -> Result<Value, DomainError> {
    for (index, observation) in observations.iter_mut().enumerate() {
        let field = format!("observations[{index}]");
        match normalize(pool, session_id, &field, observation).await {
            Ok(()) => {}
            Err(Invalid::Refused(error)) => {
                return Ok(json!({
                    "success": false,
                    "error": error,
                    "error_code": "invalid_feedback",
                }));
            }
            Err(Invalid::Failed(error)) => return Err(error),
        }
    }
    let ids = pool
        .transaction(None, async |txn| -> Result<_, SessionVariableError> {
            let created_at = Utc::now();
            let mut ids = Vec::with_capacity(observations.len());
            for observation in &observations {
                let id = Uuid::new_v4();
                txn.execute(
                    "INSERT INTO session_feedback (
                         id, session_id, source, kind, kind_other_label, evidence, impact,
                         frequency, suggestion, disposition, reviewed, created_at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, FALSE, $11)",
                    &[
                        &id,
                        &session_id,
                        &observation.source,
                        &observation.kind,
                        &observation.kind_other_label,
                        &observation.evidence,
                        &observation.impact,
                        &observation.frequency,
                        &observation.suggestion,
                        &observation.disposition,
                        &created_at,
                    ],
                )
                .await?;
                ids.push(id);
            }
            mutate_in(txn, session_id, &[EPOCH_SUBMITTED], false, |variables| {
                variables.insert(EPOCH_SUBMITTED.to_owned(), Value::Bool(true));
                ((), true)
            })
            .await?;
            Ok(ids)
        })
        .await
        .map_err(DomainError::internal)?;
    Ok(json!({"success": true, "created": ids.len(), "feedback_ids": ids}))
}

/// Python's `normalize_feedback_observations` for one entry, with its order of checks. The
/// free texts are stripped in place.
async fn normalize(
    pool: &Pool,
    session_id: Uuid,
    field: &str,
    observation: &mut Observation,
) -> Result<(), Invalid> {
    if let Some(suggestion) = &mut observation.suggestion {
        strip(suggestion, field, "suggestion")?;
    }
    strip(&mut observation.evidence, field, "evidence")?;
    if let Some(disposition) = &observation.disposition {
        let proof = Proof::in_evidence(&observation.evidence);
        check_disposition(pool, session_id, field, disposition, proof).await?;
    }
    strip(&mut observation.source, field, "source")?;
    if !names_surface(&observation.source) {
        return Err(format!(
            "{field}.source must name a Gobby surface: gobby-<server>:<tool>; \
             <surface>:<name> where surface is one of {}; or a repository path \
             starting with src/gobby/, crates/, web/src/, or docs/",
            SURFACES.join(", ")
        )
        .into());
    }
    strip(&mut observation.impact, field, "impact")?;
    let label = &mut observation.kind_other_label;
    if observation.kind == "other" {
        let label = label.get_or_insert_default();
        strip(label, field, "kind_other_label (required for kind 'other')")?;
        let slug = label.to_lowercase().replace(['_', ' '], "-");
        if KINDS.contains(&slug.as_str()) {
            return Err(format!(
                "{field}.kind_other_label restates the '{slug}' kind; use it directly"
            )
            .into());
        }
    } else if label.is_some() {
        return Err(
            format!("{field}.kind_other_label is only allowed when kind is 'other'").into(),
        );
    }
    Ok(())
}

fn strip(text: &mut String, field: &str, name: &str) -> Result<(), String> {
    *text = py_strip(text).to_owned();
    if text.is_empty() {
        return Err(format!("{field}.{name} must be a nonblank string"));
    }
    Ok(())
}

/// Python's `validate_feedback_source`.
fn names_surface(source: &str) -> bool {
    let lower_or_digit = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    if let Some((surface, name)) = source.split_once(':') {
        let server = surface.strip_prefix("gobby-").is_some_and(|server| {
            !server.is_empty() && server.chars().all(|c| lower_or_digit(c) || c == '-')
        });
        let tool = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
            && name.chars().all(|c| lower_or_digit(c) || c == '_');
        if (server && tool) || (SURFACES.contains(&surface) && !py_strip(name).is_empty()) {
            return true;
        }
    }
    REPOSITORY_PREFIXES
        .iter()
        .any(|prefix| source.len() > prefix.len() && source.starts_with(prefix))
}

/// The references offered as proof of a disposition, and where they were given.
pub(crate) struct Proof<'a> {
    task: Option<&'a str>,
    names_session: bool,
    given: &'static str,
}

impl<'a> Proof<'a> {
    /// References anywhere in a text.
    fn in_evidence(evidence: &'a str) -> Self {
        Self {
            task: task_reference(evidence),
            names_session: names_session(evidence),
            given: "in evidence",
        }
    }

    /// A text that is the reference and nothing else.
    pub(crate) fn as_ref(reference: &'a str) -> Self {
        Self {
            task: task_reference(reference).filter(|task| *task == reference),
            names_session: is_session_reference(reference),
            given: "as ref",
        }
    }
}

/// Holds a disposition to the proof the found-work ladder asks of it.
pub(crate) async fn check_disposition(
    pool: &Pool,
    session_id: Uuid,
    field: &str,
    disposition: &str,
    proof: Proof<'_>,
) -> Result<(), Invalid> {
    let refused = |problem: &str| {
        Invalid::Refused(format!(
            "{field}.disposition: Found-work ladder: {problem}. \
             Use 'fixed' for a referenced task this session claimed or closed; \
             use 'escalated' after send_message to a referenced active owner session; \
             use 'filed-task' only for a referenced rung-3 task carrying \
             needs-decision, needs-planning, or clean-window."
        ))
    };
    let filed = match disposition {
        "filed-task" => true,
        "fixed" => false,
        "escalated" if !proof.names_session => {
            return Err(refused(&format!(
                "'escalated' requires the active owner session ref \
                 (#N, UUID, or <project>#N) {}",
                proof.given
            )));
        }
        _ => return Ok(()),
    };
    let Some(reference) = proof.task else {
        return Err(refused(&format!(
            "'{disposition}' requires a #N task ref {}",
            proof.given
        )));
    };
    match proven(pool, session_id, reference, filed).await {
        Ok(Some(true)) => Ok(()),
        Ok(Some(false)) if filed => Err(refused(
            "'filed-task' is rung 3 only: the referenced task must be created \
             by this session and labeled needs-decision, needs-planning, or clean-window",
        )),
        Ok(Some(false)) => Err(refused(
            "'fixed' requires a task claimed or closed by this session or by a \
             spawned descendant session",
        )),
        Ok(None) => Err(refused(&format!("{reference} could not be resolved"))),
        Err(error) => Err(Invalid::Failed(error)),
    }
}

/// Whether the task a `#N` names in the session's project bears the disposition out, or none
/// for a reference that names no task.
async fn proven(
    pool: &Pool,
    session_id: Uuid,
    reference: &str,
    filed: bool,
) -> Result<Option<bool>, DomainError> {
    let client = pool.get().await.map_err(DomainError::internal)?;
    let project: String = client
        .query_one(
            "SELECT project_id::text FROM sessions WHERE id = $1",
            &[&session_id],
        )
        .await
        .map_err(DomainError::internal)?
        .get(0);
    let found = resolve_task_reference(&client, reference, &project)
        .await
        .map_err(DomainError::internal)?;
    let ScopedRefResolution::Found(task) = found else {
        return Ok(None);
    };
    let Ok(task) = Uuid::try_parse(&task) else {
        return Ok(None);
    };
    let row = if filed {
        let labels = RUNG_THREE_LABELS.as_slice();
        client
            .query_opt(FILED, &[&task, &session_id, &labels])
            .await
    } else {
        client.query_opt(OWNED, &[&task, &session_id]).await
    };
    Ok(row.map_err(DomainError::internal)?.map(|row| row.get(0)))
}

/// Python's `\d`.
fn is_digit(character: char) -> bool {
    character.general_category() == GeneralCategory::DecimalNumber
}

/// Python's `\w`.
fn is_word(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// The digits after each `#`, with the position of that `#`. Some may be empty.
fn sequence_references(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.match_indices('#').map(|(at, _)| {
        let rest = &text[at + 1..];
        let end = rest.find(|c| !is_digit(c)).unwrap_or(rest.len());
        (at, &rest[..end])
    })
}

/// The first `#N` in the text.
fn task_reference(text: &str) -> Option<&str> {
    sequence_references(text)
        .find(|(_, digits)| !digits.is_empty())
        .map(|(at, digits)| &text[at..=at + digits.len()])
}

/// Whether the text holds a `#N`, `<project>#N` or session UUID that stands as its own word.
fn names_session(text: &str) -> bool {
    let sequence = sequence_references(text).any(|(at, digits)| {
        !digits.is_empty()
            && !text[..at].ends_with('#')
            && !text[at + 1 + digits.len()..].starts_with(is_word)
    });
    sequence
        || text.char_indices().any(|(at, _)| {
            text.get(at..at + 36).is_some_and(is_session_uuid)
                && !text[..at].ends_with(is_word)
                && !text[at + 36..].starts_with(is_word)
        })
}

/// Whether the whole text is one `#N`, `<project>#N` or session UUID.
fn is_session_reference(text: &str) -> bool {
    let sequence = text.rsplit_once('#').is_some_and(|(project, digits)| {
        !digits.is_empty()
            && digits.chars().all(is_digit)
            && project.chars().all(|c| is_word(c) || c == '.' || c == '-')
            && (project.is_empty() || project.starts_with(is_word))
    });
    sequence || (text.len() == 36 && is_session_uuid(text))
}

/// A hyphenated UUID of version 1 to 5 in the standard variant.
fn is_session_uuid(text: &str) -> bool {
    Uuid::try_parse(text).is_ok()
        && matches!(text.as_bytes()[14], b'1'..=b'5')
        && matches!(text.as_bytes()[19], b'8' | b'9' | b'a' | b'b' | b'A' | b'B')
}

/// Replaces the derived schema with the one Python publishes.
pub(crate) fn published_schema(schema: &mut Schema) {
    let surfaces = SURFACES.join(", ");
    let source = format!(
        "Name a Gobby surface as gobby-<server>:<tool>, <surface>:<name> where surface is one \
         of {surfaces}, or a repository path starting with src/gobby/, crates/, web/src/, or \
         docs/."
    );
    let published = json!({
        "type": "object",
        "properties": {"observations": {"type": "array", "items": {
            "type": "object",
            "properties": {
                "source": {"type": "string", "description": source},
                "kind": {
                    "type": "string",
                    "enum": KINDS,
                    "description": "Pick the closest listed kind. Use 'other' only when no \
                        listed kind fits; it requires kind_other_label.",
                },
                "kind_other_label": {
                    "type": "string",
                    "description": "Short label naming the unlisted kind. Required iff kind is \
                        'other'; rejected when it restates a listed kind. Recurring labels are \
                        promoted to the enum by the nightly review loop.",
                },
                "evidence": {"type": "string"},
                "impact": {"type": "string"},
                "frequency": {"type": "string", "enum": FREQUENCIES},
                "suggestion": {"type": "string"},
                "disposition": {
                    "type": "string",
                    "enum": DISPOSITIONS,
                    "description": "How the observation was handled. An actionable Gobby defect \
                        is found work. 'fixed': include the #N task claimed or closed by this \
                        session or by a spawned descendant session. 'escalated': include the \
                        active owner session ref after send_message. 'filed-task' is rung 3 \
                        only: include the #N task this session created with needs-decision, \
                        needs-planning, or clean-window and a description explaining why rungs 1 \
                        and 2 do not apply. Unlabeled or unclaimed filings and every other \
                        defect disposition are shirked found work; the stop gate blocks and the \
                        nightly digest flags them.",
                },
            },
            "required": ["source", "kind", "evidence", "impact", "frequency"],
            "additionalProperties": false,
        }}},
        "required": ["observations"],
        "additionalProperties": false,
    });
    if let Value::Object(published) = published {
        *schema = published.into();
    }
}

#[cfg(test)]
mod tests {
    use super::Proof;

    #[test]
    fn a_handoff_reference_is_the_whole_text() {
        let session = "8dfe4c3d-d4db-4adb-9856-9d7190190f44";
        for (text, task, names_session) in [
            ("#22", Some("#22"), true),
            ("gobby#22", None, true),
            (session, None, true),
            ("see #22", None, false),
            ("#22 closed", None, false),
            ("#", None, false),
        ] {
            let proof = Proof::as_ref(text);
            let found = (proof.task, proof.names_session);
            assert_eq!(found, (task, names_session), "{text}");
        }
    }
}
