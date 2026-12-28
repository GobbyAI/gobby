//! Storage for task evidence. Admission and tool registration are separate from persistence.
//!
//! Python's contract: `record_attestation_recording` (`tasks/attestations.py:224-326`), which
//! every check here follows in order and in words. The claim flow it advances is not ported.

use chrono::{DateTime, SubsecRound, Utc};
use gobby_core::admission::py_strip;
use gobby_core::json::{Json, Style, dumps};
use gobby_core::postgres_pool::{Pool, RowError, Transaction, TransactionError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

mod admission;
mod author;
mod stage;

use crate::admission::AdmissionPolicy;
use crate::detail::{ATTESTATIONS, ReadError, attestation_rows};
use author::{admit_fresh, resolve_author};

/// `AttestationSubmission`'s evidence cap, in UTF-8 bytes of its `json.dumps` text.
const EVIDENCE_LIMIT: usize = 1_048_576;
/// `json.dumps(evidence, ensure_ascii=False, allow_nan=False)`.
const EVIDENCE_STYLE: Style = Style {
    ensure_ascii: false,
    compact: false,
    sort_keys: false,
    allow_nan: false,
};

struct AttestationRow<'a> {
    id: Uuid,
    task_id: Uuid,
    session_id: &'a str,
    body: Value,
    recorded_at: DateTime<Utc>,
}

impl AttestationRow<'_> {
    /// Append the storage metadata to the already validated submission fields.
    fn prepare_body(
        &mut self,
        mut submission: Map<String, Value>,
        sequence: i64,
        agent_definition: &str,
        agent_definition_hash: &str,
        agent_capabilities: &[String],
    ) {
        self.recorded_at = self.recorded_at.trunc_subsecs(6);
        let created_at = crate::model::isoformat(self.recorded_at).replace("+00:00", "Z");
        submission.extend([
            ("id".to_owned(), json!(self.id.to_string())),
            ("task_id".to_owned(), json!(self.task_id.to_string())),
            ("sequence".to_owned(), json!(sequence)),
            ("session_id".to_owned(), json!(self.session_id)),
            ("agent_definition".to_owned(), json!(agent_definition)),
            (
                "agent_definition_hash".to_owned(),
                json!(agent_definition_hash),
            ),
            ("agent_capabilities".to_owned(), json!(agent_capabilities)),
            ("created_at".to_owned(), json!(created_at)),
        ]);
        self.body = Value::Object(submission);
    }
}

/// Persist the prepared record in the caller's task transaction.
async fn persist_attestation(
    tx: &Transaction<'_>,
    row: &AttestationRow<'_>,
) -> Result<(), TransactionError> {
    let body = row.body.to_string();
    tx.execute(
        "INSERT INTO task_comments (id, task_id, author, author_type, body)
         VALUES ($1, $2, $3, 'task_attestation', $4)",
        &[&row.id, &row.task_id, &row.session_id, &body],
    )
    .await?;
    tx.execute(
        "UPDATE tasks SET updated_at = $1 WHERE id = $2",
        &[&row.recorded_at, &row.task_id],
    )
    .await?;
    Ok(())
}

async fn attestation_history(
    tx: &Transaction<'_>,
    task_id: &str,
) -> Result<Vec<Value>, AppendError> {
    let rows = tx.query(ATTESTATIONS, &[&task_id]).await?;
    Ok(attestation_rows(task_id, &rows)?)
}

/// Why an append wrote nothing.
#[derive(Debug)]
enum AppendError {
    Prepare(Box<stage::Selection>),
    MissingTask,
    DifferentEvidence,
    Refused(String),
    /// The definition model could not evaluate the author's definition or a rule it selects.
    Policy(String),
    History(ReadError),
    Database(TransactionError),
}

impl std::fmt::Display for AppendError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Prepare(_) => formatter.write_str("claim handoff requires checkout inspection"),
            Self::MissingTask => formatter.write_str("attestation task does not exist"),
            Self::DifferentEvidence => {
                formatter.write_str("idempotency key already names different evidence")
            }
            Self::Refused(text) => formatter.write_str(text),
            Self::Policy(text) => {
                write!(
                    formatter,
                    "attestation admission could not be evaluated: {text}"
                )
            }
            Self::History(error) => error.fmt(formatter),
            Self::Database(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for AppendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Prepare(_)
            | Self::MissingTask
            | Self::DifferentEvidence
            | Self::Refused(_)
            | Self::Policy(_) => None,
            Self::History(error) => Some(error),
            Self::Database(error) => Some(error),
        }
    }
}

impl From<ReadError> for AppendError {
    fn from(error: ReadError) -> Self {
        Self::History(error)
    }
}

impl From<TransactionError> for AppendError {
    fn from(error: TransactionError) -> Self {
        Self::Database(error)
    }
}

/// A row column that did not decode.
impl From<tokio_postgres::Error> for AppendError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Database(RowError::from(error).into())
    }
}

/// Why `record_attestation` stored nothing.
#[derive(Debug)]
pub enum AttestationRefusal {
    /// Python's `AttestationError` or `ValueError` text, answered as `{"error": text}`.
    Refused(String),
    Database,
}

impl From<AppendError> for AttestationRefusal {
    fn from(error: AppendError) -> Self {
        match error {
            AppendError::Database(_) | AppendError::History(ReadError::Database(_)) => {
                Self::Database
            }
            refused => Self::Refused(refused.to_string()),
        }
    }
}

/// Record `submission` as evidence on `task_id`, the canonical task id, by `caller`, the
/// verified calling session. Returns `{"record", "created"}`; a keyed replay of the same
/// evidence returns the stored record with `created` false.
pub async fn record_attestation(
    pool: &Pool,
    policy: &dyn AdmissionPolicy,
    caller: &str,
    task_id: &str,
    submission: Map<String, Value>,
) -> Result<Value, AttestationRefusal> {
    record_attestation_with_probe(pool, policy, caller, task_id, submission, None).await
}

/// A matching stage needs a local checkout witness. Ordinary evidence and keyed replays
/// finish in the first transaction. A stage prepares its witnesses outside the transaction,
/// then repeats admission under the same locks used for an explicit handoff.
pub async fn record_attestation_with_probe(
    pool: &Pool,
    policy: &dyn AdmissionPolicy,
    caller: &str,
    task_id: &str,
    submission: Map<String, Value>,
    checkout: Option<(Uuid, &dyn crate::write::claim_transfer::CheckoutProbe)>,
) -> Result<Value, AttestationRefusal> {
    if let Some(problem) = payload_refusal(&submission) {
        return Err(AttestationRefusal::Refused(problem.to_owned()));
    }
    let Ok(task) = Uuid::parse_str(task_id) else {
        return Err(AppendError::MissingTask.into());
    };
    let first = pool
        .transaction(None, async |tx| {
            append_checked(
                tx,
                task,
                caller,
                submission.clone(),
                Utc::now(),
                policy,
                None,
            )
            .await
        })
        .await;
    let (record, created) = match first {
        Err(AppendError::Prepare(selection)) => {
            let prepared = (*selection).prepare(pool, checkout).await?;
            pool.transaction(Some(&crate::write::claims::ClaimedTransition), async |tx| {
                prepared.lock_recipient(tx).await?;
                append_checked(
                    tx,
                    task,
                    caller,
                    submission,
                    Utc::now(),
                    policy,
                    Some(&prepared),
                )
                .await
            })
            .await?
        }
        result => result?,
    };
    Ok(json!({"record": record, "created": created}))
}

/// `AttestationSubmission.validate_payload`. The registry has already checked the recorded
/// schema; a `serde_json` number is always finite.
fn payload_refusal(submission: &Map<String, Value>) -> Option<&'static str> {
    let blank = |key: &str| {
        submission
            .get(key)
            .and_then(Value::as_str)
            .is_none_or(|text| py_strip(text).is_empty())
    };
    if ["kind", "result", "summary"].into_iter().any(blank) {
        return Some("kind, result and summary require non-whitespace content");
    }
    let evidence = submission.get("evidence").map(Json::from);
    let size = evidence.map_or(Ok(2), |evidence| {
        dumps(&evidence, EVIDENCE_STYLE).map(|text| text.len())
    });
    match size {
        Ok(size) if size <= EVIDENCE_LIMIT => None,
        Ok(_) => Some("evidence must fit within 1048576 bytes"),
        Err(_) => Some("evidence numbers must be finite"),
    }
}

/// The submission fields, with the defaults a stored record carries.
fn submission_fields() -> [(&'static str, Value); 7] {
    [
        ("kind", Value::Null),
        ("result", Value::Null),
        ("summary", Value::Null),
        ("evidence", json!({})),
        ("reference", Value::Null),
        ("supersedes_id", Value::Null),
        ("idempotency_key", Value::Null),
    ]
}

/// The submission as the history materializes it, so comparison, insertion and the returned
/// record share one representation.
fn canonical_submission(mut submission: Map<String, Value>) -> Map<String, Value> {
    for (key, default) in submission_fields() {
        submission.entry(key).or_insert(default);
    }
    submission
}

/// The submission fields a keyed replay compares.
fn submitted_content(record: &Map<String, Value>) -> [Value; 7] {
    submission_fields().map(|(key, default)| record.get(key).cloned().unwrap_or(default))
}

/// Append `submission` to `task_id`'s evidence in the caller's transaction, holding the task
/// row lock across author resolution, the history read, the keyed replay decision, admission,
/// sequence assignment and the insert. `session_id` must resolve to a registered session in
/// the task's project with an enabled, valid definition before a key can replay; `policy`
/// judges only a fresh write, against the locked history: the writer grant, declared kind and
/// result, the definition's task scope, an open task, then authorship, shape and correction.
/// Returns the stored record and whether this call created it.
#[cfg(test)]
async fn append_attestation(
    tx: &Transaction<'_>,
    task_id: Uuid,
    session_id: &str,
    submission: Map<String, Value>,
    recorded_at: DateTime<Utc>,
    policy: &dyn AdmissionPolicy,
) -> Result<(Value, bool), AppendError> {
    append_checked(
        tx,
        task_id,
        session_id,
        submission,
        recorded_at,
        policy,
        None,
    )
    .await
}

async fn append_checked(
    tx: &Transaction<'_>,
    task_id: Uuid,
    session_id: &str,
    submission: Map<String, Value>,
    recorded_at: DateTime<Utc>,
    policy: &dyn AdmissionPolicy,
    prepared: Option<&stage::Prepared>,
) -> Result<(Value, bool), AppendError> {
    let task = tx
        .query_opt(
            "SELECT project_id, closed_at IS NOT NULL FROM tasks WHERE id = $1 FOR UPDATE",
            &[&task_id],
        )
        .await?
        .ok_or(AppendError::MissingTask)?;
    let project_id: Uuid = task.try_get(0)?;
    let closed: bool = task.try_get(1)?;
    if let Some(prepared) = prepared {
        prepared.lock_inputs(tx).await?;
    }
    let author = resolve_author(tx, project_id, session_id, policy).await?;
    let submission = canonical_submission(submission);
    let history = attestation_history(tx, &task_id.to_string()).await?;
    if let Some(key) = submission
        .get("idempotency_key")
        .filter(|key| !key.is_null())
    {
        let keyed = history.iter().find(|record| {
            record["session_id"] == author.session_id && &record["idempotency_key"] == key
        });
        if let Some(original) = keyed {
            // Value equality keeps JSON types (`1` is not `true`) and ignores object key order.
            let same = original
                .as_object()
                .is_some_and(|stored| submitted_content(stored) == submitted_content(&submission));
            return if same {
                Ok((original.clone(), false))
            } else {
                Err(AppendError::DifferentEvidence)
            };
        }
    }
    let text = |key: &str| {
        submission
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    let scope = policy
        .evidence_grant(&author.body, text("kind"), text("result"))
        .map_err(AppendError::Refused)?;
    if let Some(refusal) =
        crate::close::task_scope_refusal(tx, task_id, author.session, &scope).await?
    {
        return Err(AppendError::Refused(refusal));
    }
    if closed {
        return Err(AppendError::Refused(
            "closed tasks cannot receive new attestations".to_owned(),
        ));
    }
    let recipient = admit_fresh(
        tx,
        task_id,
        project_id,
        &author,
        &submission,
        &history,
        policy,
    )
    .await?;
    let selection = match recipient {
        Some(agent) => Some(stage::select(tx, task_id, project_id, &author, agent, policy).await?),
        None => None,
    };
    match (selection, prepared) {
        (Some(selection), None) => return Err(AppendError::Prepare(Box::new(selection))),
        (Some(selection), Some(prepared)) if prepared.matches(&selection) => {}
        (None, None) => {}
        _ => {
            return Err(AppendError::Refused(
                "claim handoff changed during checkout inspection".into(),
            ));
        }
    }
    let sequence = history
        .last()
        .and_then(|record| record["sequence"].as_i64())
        .map_or(1, |last| last + 1);
    let mut row = AttestationRow {
        id: Uuid::new_v4(),
        task_id,
        session_id: &author.session_id,
        body: Value::Null,
        recorded_at,
    };
    row.prepare_body(
        submission,
        sequence,
        &author.definition,
        &author.definition_hash,
        &author.capabilities,
    );
    persist_attestation(tx, &row).await?;
    if let Some(prepared) = prepared {
        prepared.apply(tx).await?;
    }
    Ok((row.body, true))
}

#[cfg(test)]
mod tests;
