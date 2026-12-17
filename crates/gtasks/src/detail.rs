//! Task detail, session-link and comment reads.
//!
//! Ports `get_task` (`mcp_proxy/tools/tasks/_crud.py:435-470`, `_formatters.py:75-205`),
//! `get_session_tasks` and `get_task_sessions` (`tasks/_session.py:180-240`) and the
//! comment page (`servers/routes/tasks_comment_routes.py:41-72`).

use std::collections::HashSet;
use std::fmt;

use gobby_core::admission::py_strip;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::session_ref::{py_int, py_isdigit};
use serde_json::{Map, Value, json};
use tokio_postgres::{Client, Error, GenericClient, Row};
use uuid::Uuid;

use crate::model::{task_projections, timestamp};
use crate::query::{BLOCKER, projected_state};

/// Why a detail read produced no payload.
#[derive(Debug)]
pub enum ReadError {
    Database(Error),
    /// Stored evidence failed Python's integrity checks (`AttestationError`). Python raises
    /// it out of the tool, so the read fails closed instead of returning partial evidence.
    Integrity(String),
    /// A session reference form this crate does not resolve yet (`#N`, `N`, a prefix or
    /// `project#N`). The caller relays the call to Python.
    UnsupportedSessionRef(String),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => error.fmt(f),
            Self::Integrity(message) => f.write_str(message),
            Self::UnsupportedSessionRef(reference) => {
                write!(
                    f,
                    "session reference '{reference}' is not resolved natively"
                )
            }
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            _ => None,
        }
    }
}

impl From<Error> for ReadError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

/// Python `int(text)` for the text after a reference's `#`: surrounding whitespace, an
/// optional sign and single underscores between digits of any script.
fn python_int(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if !digits.split('_').all(py_isdigit) {
        return None;
    }
    let magnitude = saturated(&py_int(&digits.replace('_', "")).ok()?);
    Some(if negative { -magnitude } else { magnitude })
}

/// The value of [`py_int`]'s decimal text. One beyond `i64` saturates, which no stored
/// sequence number reaches.
fn saturated(decimal: &str) -> i64 {
    decimal.parse().unwrap_or(i64::MAX)
}

/// `_is_path_format` (`mcp_proxy/tools/tasks/_helpers.py:19-24`).
fn is_path_format(reference: &str) -> bool {
    reference.contains('.') && reference.split('.').all(py_isdigit)
}

/// Whether [`resolve_mcp_task_reference`] resolves `reference` inside a given project. Its
/// refusals there are Python's `TaskNotFoundError`; every other refusal is a `ValueError`.
pub(crate) fn is_scoped_reference(reference: &str) -> bool {
    reference.contains('#') || is_path_format(reference) || py_isdigit(reference)
}

/// `resolve_task_id_for_mcp` (`mcp_proxy/tools/tasks/_resolution.py:12-55`).
///
/// `#N`, `<project>#N`, bare `N` and dotted paths resolve inside `project`. Any other text is looked up
/// by UUID without project scope, so callers outside confinement can read any task (H1).
/// The inner error is Python's `str(exc)`.
pub async fn resolve_mcp_task_reference(
    client: &Client,
    reference: &str,
    project: Option<&str>,
) -> Result<Result<String, String>, Error> {
    if let Some(project) = project.filter(|project| !project.is_empty())
        && is_scoped_reference(reference)
    {
        return if py_isdigit(reference) {
            scoped_reference(client, &format!("#{reference}"), project).await
        } else {
            scoped_reference(client, reference, project).await
        };
    }
    // Storage `get_task` without a project (storage/tasks/_read.py:19-51). Its
    // ValueError answers before the resolver's own "Task with UUID" text.
    if reference.contains('#') || py_isdigit(reference) {
        return Ok(Err(format!(
            "Task {reference} requires project_id for seq_num lookup"
        )));
    }
    let Ok(id) = Uuid::parse_str(reference) else {
        return Ok(Err(format!("Task {reference} not found")));
    };
    let found = client
        .query_opt("SELECT 1 FROM tasks WHERE id = $1", &[&id])
        .await?;
    Ok(match found {
        Some(_) => Ok(reference.to_owned()),
        None => Err(format!("Task {reference} not found")),
    })
}

/// `resolve_task_reference` for `#N`, `<project>#N` and path forms
/// (`storage/tasks/_id.py:36-99`). The reference splits at its first `#`; the qualifier before
/// it is checked against the scoped project's name only once the sequence is valid.
pub(crate) async fn scoped_reference(
    client: &Client,
    reference: &str,
    project: &str,
) -> Result<Result<String, String>, Error> {
    if reference.is_empty() {
        return Ok(Err("Empty task reference".to_owned()));
    }
    let sequence = match reference.split_once('#') {
        Some((qualifier, rest)) => match python_int(rest) {
            Some(sequence) => Some((qualifier, sequence)),
            None => return Ok(Err(format!("Invalid seq_num format: {reference}"))),
        },
        // Python does not catch `int()`'s own `ValueError` for a bare number.
        None if py_isdigit(reference) => match py_int(reference) {
            Ok(decimal) => Some(("", saturated(&decimal))),
            Err(error) => return Ok(Err(error.to_string())),
        },
        None => None,
    };
    if let Some((qualifier, sequence)) = sequence {
        if sequence <= 0 {
            return Ok(Err(format!(
                "Invalid seq_num: {reference} (must be positive)"
            )));
        }
        if !qualifier.is_empty() {
            let name = client
                .query_opt(
                    "SELECT name FROM projects WHERE id = $1::text::uuid",
                    &[&project],
                )
                .await?
                .map(|row| row.try_get::<_, String>(0))
                .transpose()?;
            match name {
                None => {
                    return Ok(Err(format!(
                        "Task reference '{reference}' has no scoped project"
                    )));
                }
                Some(name) if name != qualifier => {
                    return Ok(Err(format!(
                        "Task reference '{reference}' does not match scoped project '{name}'"
                    )));
                }
                Some(_) => {}
            }
        }
        let row = client
            .query_opt(
                "SELECT id::text FROM tasks WHERE project_id = $1::text::uuid AND seq_num = $2::bigint",
                &[&project, &sequence],
            )
            .await?;
        return Ok(match row {
            Some(row) => Ok(row.try_get(0)?),
            None => Err(format!("Task {reference} not found in project")),
        });
    }
    let row = client
        .query_opt(
            "SELECT id::text FROM tasks WHERE project_id = $1::text::uuid AND path_cache = $2",
            &[&project, &reference],
        )
        .await?;
    Ok(match row {
        Some(row) => Ok(row.try_get(0)?),
        None => Err(format!("Task with path '{reference}' not found in project")),
    })
}

/// Load `Task.to_dict()` with its projected blocking state (`model::task_projections`).
pub async fn load_task(client: &Client, id: &str) -> Result<Option<Map<String, Value>>, Error> {
    let Ok(id) = Uuid::parse_str(id) else {
        return Ok(None);
    };
    let sql = format!(
        "SELECT t.*, ({}) AS projected_state FROM tasks t WHERE t.id = $1",
        projected_state()
    );
    match client.query_opt(&sql, &[&id]).await? {
        Some(row) => match task_projections(&row)?.0 {
            Value::Object(fields) => Ok(Some(fields)),
            _ => Ok(None),
        },
        None => Ok(None),
    }
}

/// Return the `get_task` payload: the brief card, or the full record when `brief` is
/// false. An unresolved reference returns `{"error": <Python message>, "found": false}`.
pub async fn get_task(
    client: &Client,
    reference: &str,
    project: &str,
    brief: bool,
) -> Result<Value, ReadError> {
    let id = match resolve_mcp_task_reference(client, reference, Some(project)).await? {
        Ok(id) => id,
        Err(error) => return Ok(json!({"error": error, "found": false})),
    };
    let Some(task) = load_task(client, &id).await? else {
        return Ok(json!({"error": format!("Task {reference} not found"), "found": false}));
    };
    if brief {
        return brief_card(client, task).await;
    }
    let task_id = task_id(&task);
    let mut result = task;
    let dependency = |row: &Row| -> Result<Value, Error> {
        Ok(json!({
            "id": row.try_get::<_, i32>("id")?,
            "task_id": row.try_get::<_, String>("task_id")?,
            "depends_on": row.try_get::<_, String>("depends_on")?,
            "dep_type": row.try_get::<_, String>("dep_type")?,
            "created_at": timestamp(row, "created_at")?,
        }))
    };
    let (blocked_by, blocking) = dependency_rows(client, &task_id).await?;
    result.insert(
        "dependencies".into(),
        json!({
            "blocked_by": blocked_by.iter().map(dependency).collect::<Result<Vec<_>, _>>()?,
            "blocking": blocking.iter().map(dependency).collect::<Result<Vec<_>, _>>()?,
        }),
    );
    result.insert(
        "candidate_sent_at".into(),
        candidate_sent_at(client, &task_id).await?,
    );
    result.insert("receipts".into(), close_receipts(client, &task_id).await?);
    result.insert(
        "attestations".into(),
        Value::Array(attestations(client, &task_id).await?),
    );
    Ok(Value::Object(result))
}

/// Persisted task fields used by the hook rule helpers.
pub struct RuleTaskRecord {
    pub has_linked_commits: bool,
    pub projected_state: String,
    pub task_type: Option<String>,
    pub labels: Vec<String>,
}

/// Why [`read_rule_task_in`] produced no record.
#[derive(Debug)]
pub enum RuleTaskReadError {
    Storage(TransactionError),
    Read(ReadError),
}

impl fmt::Display for RuleTaskReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => error.fmt(f),
            Self::Read(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for RuleTaskReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::Read(error) => Some(error),
        }
    }
}

/// The id or sequence a rule task reference names, or `None` when it names no task.
fn rule_task_lookup(reference: &str) -> Option<(Option<Uuid>, Option<i32>)> {
    match reference
        .strip_prefix('#')
        .or_else(|| py_isdigit(reference).then_some(reference))
    {
        Some(text) => python_int(text)
            .and_then(|number| i32::try_from(number).ok())
            .map(|number| (None, Some(number))),
        None => Uuid::parse_str(reference).ok().map(|id| (Some(id), None)),
    }
}

/// Count matches before applying scope so confinement cannot hide ambiguity.
fn rule_task_sql(projection: &str) -> String {
    format!(
        "WITH matches AS (
             SELECT id FROM tasks WHERE id = $1::uuid OR seq_num = $2::integer LIMIT 2
         )
         SELECT {projection} FROM tasks t JOIN matches m ON m.id = t.id
         WHERE (SELECT count(*) FROM matches) = 1
           AND ($3::uuid IS NULL OR t.project_id = $3)"
    )
}

fn rule_task_projection() -> String {
    format!("t.*, {} AS projected_state", projected_state())
}

async fn read_rule_task_projection(
    client: &Client,
    reference: &str,
    project: Option<Uuid>,
    projection: &str,
) -> Result<Option<Row>, Error> {
    let Some((id, sequence)) = rule_task_lookup(reference) else {
        return Ok(None);
    };
    client
        .query_opt(&rule_task_sql(projection), &[&id, &sequence, &project])
        .await
}

/// Resolve a globally unique task reference and apply the admitted project scope.
pub async fn read_rule_task(
    client: &Client,
    reference: &str,
    project: Option<Uuid>,
) -> Result<Option<RuleTaskRecord>, ReadError> {
    let projection = rule_task_projection();
    let Some(row) = read_rule_task_projection(client, reference, project, &projection).await?
    else {
        return Ok(None);
    };
    rule_task_record(&row).map(Some)
}

/// [`read_rule_task`] inside the caller's transaction.
pub async fn read_rule_task_in(
    txn: &Transaction<'_>,
    reference: &str,
    project: Option<Uuid>,
) -> Result<Option<RuleTaskRecord>, RuleTaskReadError> {
    let Some((id, sequence)) = rule_task_lookup(reference) else {
        return Ok(None);
    };
    let sql = rule_task_sql(&rule_task_projection());
    let row = txn
        .query_opt(&sql, &[&id, &sequence, &project])
        .await
        .map_err(RuleTaskReadError::Storage)?;
    row.as_ref()
        .map(rule_task_record)
        .transpose()
        .map_err(RuleTaskReadError::Read)
}

fn rule_task_record(row: &Row) -> Result<RuleTaskRecord, ReadError> {
    let (task, _) = task_projections(row)?;
    let projected_state = task["state"]["name"]
        .as_str()
        .ok_or_else(|| ReadError::Integrity("task projection has no state name".into()))?;
    Ok(RuleTaskRecord {
        has_linked_commits: task["commits"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        projected_state: projected_state.to_owned(),
        task_type: task["task_type"].as_str().map(str::to_owned),
        labels: task["labels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    })
}

/// Read durable stop-wait evidence for a unique task in the admitted project.
///
/// A missing, ambiguous, or out-of-project reference gives `None`.
pub async fn read_task_durable_stop_wait(
    client: &Client,
    reference: &str,
    project: Uuid,
) -> Result<Option<bool>, ReadError> {
    // condition_helpers.py:663–684 uses active external blockers or a documented escalation.
    // storage/tasks/_models.py:274–290 treats an open task's escalation timestamp as a flag.
    let projection = format!(
        "{BLOCKER}, t.is_escalated OR (t.escalated_at IS NOT NULL AND t.closed_at IS NULL),
         t.escalation_reason"
    );
    let Some(row) =
        read_rule_task_projection(client, reference, Some(project), &projection).await?
    else {
        return Ok(None);
    };
    let blocked: bool = row.try_get(0)?;
    let escalated: bool = row.try_get(1)?;
    let reason: Option<&str> = row.try_get(2)?;
    Ok(Some(
        blocked || (escalated && reason.is_some_and(|reason| !py_strip(reason).is_empty())),
    ))
}

fn task_id(task: &Map<String, Value>) -> String {
    task["id"].as_str().unwrap_or_default().to_owned()
}

/// `get_blockers` and `get_blocking` (`storage/task_dependencies.py:107-121`). Python sets
/// no order; rows come back in insertion (`id`) order.
async fn dependency_rows(client: &Client, task_id: &str) -> Result<(Vec<Row>, Vec<Row>), Error> {
    const COLUMNS: &str =
        "SELECT id, task_id::text AS task_id, depends_on::text AS depends_on, dep_type, created_at
         FROM task_dependencies";
    let blocked_by = client
        .query(
            &format!(
                "{COLUMNS} WHERE task_id = $1::text::uuid AND dep_type = 'blocks' ORDER BY id"
            ),
            &[&task_id],
        )
        .await?;
    let blocking = client
        .query(
            &format!(
                "{COLUMNS} WHERE depends_on = $1::text::uuid AND dep_type = 'blocks' ORDER BY id"
            ),
            &[&task_id],
        )
        .await?;
    Ok((blocked_by, blocking))
}

/// `task_state_payload` (`_formatters.py:75-85`).
pub(crate) fn state_payload(task: &Map<String, Value>) -> Value {
    let state = &task["state"];
    let flag = |key: &str| state.get(key).cloned().unwrap_or(json!(false));
    json!({
        "is_closed": flag("is_closed"),
        "closed_at": state.get("closed_at").cloned().unwrap_or(Value::Null),
        "is_claimed": flag("is_claimed"),
        "claimed_by_session_id": state.get("owner_session_id").cloned().unwrap_or(Value::Null),
        "is_blocked": flag("is_blocked"),
        "is_escalated": flag("is_escalated"),
    })
}

/// `dependency_payload` (`_formatters.py:125-142`).
async fn dependency_summary(
    client: &Client,
    row: &Row,
    linked_column: &str,
) -> Result<Value, Error> {
    let linked_id: String = row.try_get(linked_column)?;
    let dep_type: String = row.try_get("dep_type")?;
    Ok(match load_task(client, &linked_id).await? {
        None => json!({
            "ref": linked_id.get(..8).unwrap_or(&linked_id),
            "id": linked_id,
            "title": null,
            "state": null,
            "dep_type": dep_type,
        }),
        Some(linked) => json!({
            "ref": linked["ref"],
            "id": linked["id"],
            "title": linked["title"],
            "state": state_payload(&linked),
            "dep_type": dep_type,
        }),
    })
}

/// `brief_task_card` (`_formatters.py:145-205`).
async fn brief_card(client: &Client, task: Map<String, Value>) -> Result<Value, ReadError> {
    let task_id = task_id(&task);
    let (blocked_by, blocking) = dependency_rows(client, &task_id).await?;
    let mut blocked_summaries = Vec::with_capacity(blocked_by.len());
    for row in &blocked_by {
        blocked_summaries.push(dependency_summary(client, row, "depends_on").await?);
    }
    let mut blocking_summaries = Vec::with_capacity(blocking.len());
    for row in &blocking {
        blocking_summaries.push(dependency_summary(client, row, "task_id").await?);
    }
    let list = |key: &str| match &task[key] {
        Value::Null => json!([]),
        value => value.clone(),
    };
    // The key order of `task_summary_payload` (`_formatters.py:145-170`).
    let mut card = json!({
        "ref": task["ref"],
        "id": task["id"],
        "seq_num": task["seq_num"],
        "title": task["title"],
        "task_type": task["task_type"],
        "category": task["category"],
        "priority": task["priority"],
        "path_cache": task["path_cache"],
        "description": task["description"],
        "validation_criteria": task["validation_criteria"],
        "labels": list("labels"),
        "parent_task_id": task["parent_task_id"],
        "created_at": task["created_at"],
        "updated_at": task["updated_at"],
        "state": state_payload(&task),
        "dependencies": {"blocked_by": blocked_summaries, "blocking": blocking_summaries},
        "assigned_agent": task["assigned_agent"],
        "implementation_domain": task["implementation_domain"],
        "additional_skills": list("additional_skills"),
    });
    // `model_dump(include=...)` keeps the model's field order (`tasks/attestations.py:38-80`).
    const BRIEF_ATTESTATION: [&str; 8] = [
        "kind",
        "result",
        "summary",
        "reference",
        "supersedes_id",
        "id",
        "sequence",
        "session_id",
    ];
    let attestations = attestations(client, &task_id)
        .await?
        .into_iter()
        .map(|record| {
            BRIEF_ATTESTATION
                .iter()
                .map(|key| ((*key).to_owned(), record[*key].clone()))
                .collect::<Map<_, _>>()
                .into()
        })
        .collect::<Vec<Value>>();
    card["attestations"] = Value::Array(attestations);
    Ok(card)
}

/// `candidate_sent_times` for one task (`storage/tasks/_queries.py:208-241`).
pub(crate) async fn candidate_sent_at(client: &Client, task_id: &str) -> Result<Value, Error> {
    let row = client
        .query_opt(
            "SELECT events.sent_at AS candidate_sent_at
             FROM tasks
             JOIN (
                SELECT sender.project_id,
                       SUBSTRING(m.content FROM
                           '(?:^|[[:space:]])EVENT=CANDIDATE[[:space:]]+TASK=#([0-9]+)(?:[[:space:]]|$)')
                           AS seq_text,
                       MIN(m.sent_at) AS sent_at
                FROM inter_session_messages m
                JOIN sessions sender ON sender.id = m.from_session
                WHERE m.content LIKE '%EVENT=CANDIDATE%'
                GROUP BY 1, 2
             ) events
               ON events.project_id = tasks.project_id
              AND events.seq_text = tasks.seq_num::text
             WHERE tasks.id = $1::text::uuid",
            &[&task_id],
        )
        .await?;
    match row {
        Some(row) => timestamp(&row, "candidate_sent_at"),
        None => Ok(Value::Null),
    }
}

/// `list_close_receipts` as `[kind, commit_sha, recorded_at, facts]` rows
/// (`tasks/close_receipts.py:124-133,189-212`). Unreadable bodies are skipped, as in Python.
pub(crate) async fn close_receipts(client: &Client, task_id: &str) -> Result<Value, Error> {
    close_receipt_rows(&client.query(CLOSE_RECEIPTS, &[&task_id]).await?)
}

/// The rows [`close_receipt_rows`] reads, for task id `$1`.
pub(crate) const CLOSE_RECEIPTS: &str = "SELECT body, created_at FROM task_comments
     WHERE task_id = $1::text::uuid AND author_type = 'close_receipt'
     ORDER BY created_at, id";

/// [`close_receipts`] over rows already read with [`CLOSE_RECEIPTS`].
pub(crate) fn close_receipt_rows(rows: &[Row]) -> Result<Value, Error> {
    let mut receipts = Vec::new();
    for row in rows {
        let body: String = row.try_get("body")?;
        let Ok(Value::Object(body)) = serde_json::from_str::<Value>(&body) else {
            continue;
        };
        let (Some(kind), Some(Value::String(sha)), Some(facts @ Value::Object(_))) =
            (body.get("kind"), body.get("commit_sha"), body.get("facts"))
        else {
            continue;
        };
        if kind != "landing" {
            continue;
        }
        receipts.push(json!([kind, sha, timestamp(row, "created_at")?, facts]));
    }
    Ok(Value::Array(receipts))
}

/// `list_attestations` as `model_dump(mode="json")` records in sequence order
/// (`tasks/attestations.py:73-202`). Bodies are stored `model_dump_json()` output, so each
/// record is its stored body with absent defaults filled, in the model's field order.
pub(crate) async fn attestations(client: &Client, task_id: &str) -> Result<Vec<Value>, ReadError> {
    attestations_in(client, task_id).await
}

/// Read attestation history through the supplied client or task transaction.
pub(crate) async fn attestations_in(
    client: &impl GenericClient,
    task_id: &str,
) -> Result<Vec<Value>, ReadError> {
    attestation_rows(task_id, &client.query(ATTESTATIONS, &[&task_id]).await?)
}

/// The rows [`attestation_rows`] reads, for task id `$1`.
pub(crate) const ATTESTATIONS: &str = "SELECT id::text, task_id::text, author, body
     FROM task_comments
     WHERE task_id = $1::text::uuid AND author_type = 'task_attestation'";

/// [`attestations_in`] over rows already read with [`ATTESTATIONS`].
pub(crate) fn attestation_rows(task_id: &str, rows: &[Row]) -> Result<Vec<Value>, ReadError> {
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        records.push(stored_attestation(row)?);
    }
    records.sort_by_key(|record| record["sequence"].as_i64().unwrap_or_default());
    validate_history(task_id, &records)?;
    Ok(records)
}

const IDENTITY_MISMATCH: &str = "attestation identity disagrees with stored provenance";

/// `_stored_record` (`tasks/attestations.py:183-191`) with the shape checks its model needs.
fn stored_attestation(row: &Row) -> Result<Value, ReadError> {
    let invalid = || ReadError::Integrity("stored attestation body is invalid".to_owned());
    let body: String = row.try_get("body")?;
    let Ok(Value::Object(mut record)) = serde_json::from_str::<Value>(&body) else {
        return Err(invalid());
    };
    for key in [
        "kind",
        "result",
        "summary",
        "id",
        "task_id",
        "session_id",
        "agent_definition",
        "agent_definition_hash",
        "created_at",
    ] {
        if !record.get(key).is_some_and(Value::is_string) {
            return Err(invalid());
        }
    }
    if !record
        .get("sequence")
        .and_then(Value::as_i64)
        .is_some_and(|n| n > 0)
        || !record
            .get("agent_capabilities")
            .is_some_and(Value::is_array)
    {
        return Err(invalid());
    }
    let provenance: [String; 3] = [row.try_get(0)?, row.try_get(1)?, row.try_get(2)?];
    if ["id", "task_id", "session_id"]
        .iter()
        .zip(&provenance)
        .any(|(key, stored)| record[*key] != stored.as_str())
    {
        return Err(ReadError::Integrity(IDENTITY_MISMATCH.to_owned()));
    }
    for (key, default) in [
        ("evidence", json!({})),
        ("reference", Value::Null),
        ("supersedes_id", Value::Null),
        ("idempotency_key", Value::Null),
    ] {
        record.entry(key).or_insert(default);
    }
    if let Some(canonical) = record["created_at"]
        .as_str()
        .and_then(crate::model::pydantic_datetime)
    {
        record.insert("created_at".to_owned(), Value::String(canonical));
    }
    // `model_dump` writes the model's field order (`tasks/attestations.py:38-80`). Each key
    // moves with its value unchanged; a key the model does not name follows them.
    let mut ordered = Map::new();
    for key in [
        "kind",
        "result",
        "summary",
        "evidence",
        "reference",
        "supersedes_id",
        "idempotency_key",
        "id",
        "task_id",
        "sequence",
        "session_id",
        "agent_definition",
        "agent_definition_hash",
        "agent_capabilities",
        "created_at",
    ] {
        if let Some(value) = record.remove(key) {
            ordered.insert(key.to_owned(), value);
        }
    }
    ordered.append(&mut record);
    Ok(Value::Object(ordered))
}

/// `_is_canonical_uuid` (`tasks/attestations.py:168-172`).
fn canonical_uuid(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|text| Uuid::parse_str(text).is_ok_and(|id| id.to_string() == text))
}

/// `validate_attestation_history` (`tasks/attestations.py:137-165`).
fn validate_history(task_id: &str, history: &[Value]) -> Result<(), ReadError> {
    let fail = |message: &str| Err(ReadError::Integrity(message.to_owned()));
    if !canonical_uuid(&json!(task_id)) {
        return fail("attestation task identity must be a canonical UUID");
    }
    let mut seen: Vec<&Value> = Vec::new();
    let mut superseded: HashSet<&str> = HashSet::new();
    let mut keys: HashSet<(&str, &str)> = HashSet::new();
    for (index, record) in history.iter().enumerate() {
        if !["id", "task_id", "session_id"]
            .iter()
            .all(|key| canonical_uuid(&record[*key]))
        {
            return fail("attestation provenance identities must be canonical UUIDs");
        }
        let id = record["id"].as_str().unwrap_or_default();
        let session = record["session_id"].as_str().unwrap_or_default();
        let expected = i64::try_from(index + 1).unwrap_or(i64::MAX);
        if record["task_id"] != task_id
            || record["sequence"].as_i64() != Some(expected)
            || seen.iter().any(|earlier| earlier["id"] == id)
        {
            return fail("attestation history identity or sequence is invalid");
        }
        if let Some(key) = record["idempotency_key"].as_str()
            && !keys.insert((session, key))
        {
            return fail("attestation history repeats an idempotency key");
        }
        if let Some(target) = record["supersedes_id"].as_str() {
            let original = seen.iter().find(|earlier| earlier["id"] == target);
            let valid = original.is_some_and(|original| {
                !superseded.contains(target)
                    && original["kind"] == record["kind"]
                    && original["session_id"] == record["session_id"]
            });
            if !valid {
                return fail("attestation history has an invalid correction");
            }
            superseded.insert(target);
        }
        seen.push(record);
    }
    Ok(())
}

/// Return `{"ref", "task_id", "sessions"}` for a resolved task, newest link first
/// (`tasks/_session.py:225-239`). `task_id` is a UUID or a reference already resolved by
/// [`resolve_mcp_task_reference`] in the caller's project.
pub async fn get_task_sessions(client: &Client, task_id: &str) -> Result<Value, ReadError> {
    let resolved = match resolve_mcp_task_reference(client, task_id, None).await? {
        Ok(id) => id,
        Err(error) => return Ok(json!({"error": error})),
    };
    let task = load_task(client, &resolved).await?;
    let rows = client
        .query(
            "SELECT id, session_id::text AS session_id, task_id::text AS task_id, action, created_at
             FROM session_tasks WHERE task_id = $1::text::uuid ORDER BY created_at DESC",
            &[&resolved],
        )
        .await?;
    let sessions = rows
        .iter()
        .map(|row| {
            Ok(json!({
                "id": row.try_get::<_, i32>("id")?,
                "session_id": row.try_get::<_, String>("session_id")?,
                "task_id": row.try_get::<_, String>("task_id")?,
                "action": row.try_get::<_, String>("action")?,
                "created_at": timestamp(row, "created_at")?,
            }))
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let reference = task
        .as_ref()
        .and_then(|task| task["seq_num"].as_i64().filter(|seq| *seq != 0))
        .map_or_else(|| resolved.clone(), |seq| format!("#{seq}"));
    Ok(json!({"ref": reference, "task_id": resolved, "sessions": sessions}))
}

/// Resolve a canonical session UUID (`storage/session_resolution.py:136-172`) without
/// project scope.
async fn resolve_session(
    client: &Client,
    reference: &str,
) -> Result<Result<String, String>, ReadError> {
    let Ok(id) = Uuid::parse_str(reference) else {
        return Err(ReadError::UnsupportedSessionRef(reference.to_owned()));
    };
    if let Some(row) = client
        .query_opt("SELECT id::text FROM sessions WHERE id = $1", &[&id])
        .await?
    {
        return Ok(Ok(row.try_get(0)?));
    }
    let canonical = id.to_string();
    let matches = client
        .query(
            "SELECT id::text FROM sessions WHERE external_id = $1 LIMIT 5",
            &[&canonical],
        )
        .await?
        .iter()
        .map(|row| row.try_get::<_, String>(0))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(match matches.as_slice() {
        [] => Err(format!("Session '{reference}' not found")),
        [only] => Ok(only.clone()),
        many => {
            let suffix = if many.len() > 3 { "..." } else { "" };
            Err(format!(
                "Ambiguous session reference '{reference}' — external_id matches {} sessions in \
                 database (ids: {}{suffix}). Pass the primary-key UUID to disambiguate.",
                many.len(),
                many[..3.min(many.len())].join(", ")
            ))
        }
    })
}

/// Return `{"session_id", "tasks"}` for the explicit resolved session, else the
/// caller's context session, newest link first (`tasks/_session.py:180-206`).
pub async fn get_session_tasks(
    client: &Client,
    explicit: Option<&str>,
    context: Option<&str>,
) -> Result<Value, ReadError> {
    let Some(effective) = explicit
        .filter(|id| !id.is_empty())
        .or(context.filter(|id| !id.is_empty()))
    else {
        return Ok(json!({"error": "No session_id provided and no session context available."}));
    };
    let session = match resolve_session(client, effective).await? {
        Ok(session) => session,
        Err(error) => {
            return Ok(json!({"error": format!("Invalid session_id '{effective}': {error}")}));
        }
    };
    let rows = client
        .query(
            "SELECT st.task_id::text AS task_id, st.action, st.created_at AS link_created_at
             FROM session_tasks st JOIN tasks t ON t.id = st.task_id
             WHERE st.session_id = $1::text::uuid ORDER BY st.created_at DESC",
            &[&session],
        )
        .await?;
    let mut tasks = Vec::with_capacity(rows.len());
    for row in &rows {
        let task_id: String = row.try_get("task_id")?;
        let Some(task) = load_task(client, &task_id).await? else {
            continue;
        };
        tasks.push(json!({
            "task": brief_card(client, task).await?,
            "action": row.try_get::<_, String>("action")?,
            "link_created_at": timestamp(row, "link_created_at")?,
        }));
    }
    Ok(json!({"session_id": session, "tasks": tasks}))
}

/// Read the task for the session's newest `worked_on` link, optionally matched by exact task ID.
pub async fn get_worked_on_task(
    client: &Client,
    session_id: &str,
    project_id: Uuid,
    task_id: Option<&str>,
) -> Result<Option<Map<String, Value>>, Error> {
    let row = client
        .query_opt(
            "SELECT t.*
             FROM tasks t
             JOIN session_tasks st ON t.id = st.task_id
             WHERE st.session_id = $1::text::uuid
               AND st.action = 'worked_on'
               AND ($2::text IS NULL OR st.task_id::text = $2)
               AND t.project_id = $3
             ORDER BY st.created_at DESC
             LIMIT 1",
            &[&session_id, &task_id, &project_id],
        )
        .await?;
    match row {
        Some(row) => match task_projections(&row)?.0 {
            Value::Object(fields) => Ok(Some(fields)),
            _ => Ok(None),
        },
        None => Ok(None),
    }
}

/// Return one page of a task's comments in creation order as `{"comments", "count", "total"}`.
/// Every comment row counts, including receipt and attestation rows, as in Python.
pub async fn task_comments(
    client: &Client,
    task_id: &str,
    limit: i64,
    offset: i64,
) -> Result<Value, Error> {
    let total: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM task_comments WHERE task_id = $1::text::uuid",
            &[&task_id],
        )
        .await?
        .try_get(0)?;
    let rows = client
        .query(
            &format!(
                "SELECT {COMMENT_COLUMNS} FROM task_comments WHERE task_id = $1::text::uuid
                 ORDER BY created_at ASC LIMIT $2 OFFSET $3"
            ),
            &[&task_id, &limit, &offset],
        )
        .await?;
    let comments = rows
        .iter()
        .map(comment_json)
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(json!({"comments": comments, "count": comments.len(), "total": total}))
}

/// The `task_comments` columns [`comment_json`] reads, in Python's row order.
pub(crate) const COMMENT_COLUMNS: &str = "id::text AS id, task_id::text AS task_id,
    parent_comment_id::text AS parent_comment_id, author, author_type, body,
    created_at, updated_at";

/// One comment row selected with [`COMMENT_COLUMNS`].
pub(crate) fn comment_json(row: &Row) -> Result<Value, Error> {
    Ok(json!({
        "id": row.try_get::<_, String>("id")?,
        "task_id": row.try_get::<_, String>("task_id")?,
        "parent_comment_id": row.try_get::<_, Option<String>>("parent_comment_id")?,
        "author": row.try_get::<_, String>("author")?,
        "author_type": row.try_get::<_, String>("author_type")?,
        "body": row.try_get::<_, String>("body")?,
        "created_at": timestamp(row, "created_at")?,
        "updated_at": timestamp(row, "updated_at")?,
    }))
}
