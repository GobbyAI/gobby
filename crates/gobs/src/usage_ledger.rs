//! Scoped token events and unsplit provider-reported spend.

mod spend;

use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::json::{Json, PYTHON, dumps};
use gobby_core::session_ref::{SessionRefError, python_uuid, resolve_reference};
use gobby_tasks::refs::{ScopedRefResolution, resolve_task_reference};
use serde_json::{Map, Value, json};
use tokio_postgres::{Client, Row};
use uuid::Uuid;

const COUNTERS: [&str; 6] = [
    "rows",
    "api_calls",
    "input_tokens",
    "output_tokens",
    "cache_creation_tokens",
    "cache_read_tokens",
];

#[derive(Debug)]
pub(crate) enum LedgerError {
    Invalid(&'static str),
    Forbidden(String),
    Query(tokio_postgres::Error),
}

impl From<tokio_postgres::Error> for LedgerError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Query(error)
    }
}

#[derive(Clone, Copy)]
enum Subject {
    Session(Uuid),
    Task(Uuid),
}

impl Subject {
    fn is_session(self) -> bool {
        matches!(self, Self::Session(_))
    }

    fn id(self) -> Uuid {
        match self {
            Self::Session(id) | Self::Task(id) => id,
        }
    }

    fn json(self) -> Value {
        match self {
            Self::Session(id) => json!({"session_id": id.to_string()}),
            Self::Task(id) => json!({"task_id": id.to_string()}),
        }
    }
}

async fn scoped_session(
    client: &Client,
    reference: &str,
    project: Uuid,
) -> Result<Uuid, LedgerError> {
    let refused =
        || LedgerError::Forbidden(format!("Session {reference} is not in the calling project"));
    let id = match resolve_reference(client, reference, Some(&project.to_string())).await {
        Ok(id) => Uuid::parse_str(&id).map_err(|_| refused())?,
        Err(SessionRefError::Query(error)) => return Err(error.into()),
        Err(_) => return Err(refused()),
    };
    client
        .query_opt(
            "SELECT id FROM sessions WHERE id = $1 AND project_id = $2",
            &[&id, &project],
        )
        .await?
        .ok_or_else(refused)?;
    Ok(id)
}

async fn scoped_task(client: &Client, reference: &str, project: Uuid) -> Result<Uuid, LedgerError> {
    let refused =
        || LedgerError::Forbidden(format!("Task {reference} is not in the calling project"));
    let canonical = python_uuid(reference);
    let lookup = canonical.as_deref().unwrap_or(reference);
    if canonical.is_none() && lookup.split('-').count() == 5 {
        return Err(refused());
    }
    match resolve_task_reference(client, lookup, &project.to_string()).await? {
        ScopedRefResolution::Found(id) => Uuid::parse_str(&id).map_err(|_| refused()),
        _ => Err(refused()),
    }
}

async fn subject(
    client: &Client,
    session: Option<&str>,
    task: Option<&str>,
    project: Option<Uuid>,
) -> Result<Subject, LedgerError> {
    if let Some(project) = project {
        // Python resolves supplied references before checking that only one was supplied.
        let session = match session {
            Some(reference) => Some(scoped_session(client, reference, project).await?),
            None => None,
        };
        let task = match task {
            Some(reference) => Some(scoped_task(client, reference, project).await?),
            None => None,
        };
        return match (session, task) {
            (Some(id), None) => Ok(Subject::Session(id)),
            (None, Some(id)) => Ok(Subject::Task(id)),
            _ => Err(EXACTLY_ONE),
        };
    }
    match (session, task) {
        (Some(id), None) => parse_uuid(id, "session_id must be a UUID").map(Subject::Session),
        (None, Some(id)) => parse_uuid(id, "task_id must be a UUID").map(Subject::Task),
        _ => Err(EXACTLY_ONE),
    }
}

const EXACTLY_ONE: LedgerError =
    LedgerError::Invalid("exactly one of session_id and task_id is required");
const BAD_CURSOR: LedgerError = LedgerError::Invalid("malformed usage ledger cursor");

fn parse_uuid(value: &str, error: &'static str) -> Result<Uuid, LedgerError> {
    python_uuid(value)
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or(LedgerError::Invalid(error))
}

struct Cursor(DateTime<Utc>, Uuid, String);

impl Cursor {
    fn decode(value: &str) -> Result<Self, LedgerError> {
        let bytes = URL_SAFE
            .decode(value)
            .or_else(|_| STANDARD.decode(value))
            .map_err(|_| BAD_CURSOR)?;
        let [at, id, key] =
            serde_json::from_slice::<[String; 3]>(&bytes).map_err(|_| BAD_CURSOR)?;
        let at = DateTime::parse_from_rfc3339(&at)
            .map(|date| date.with_timezone(&Utc))
            .or_else(|_| {
                at.parse::<chrono::NaiveDateTime>()
                    .map(|date| date.and_utc())
            })
            .map_err(|_| BAD_CURSOR)?;
        let id = parse_uuid(&id, "malformed usage ledger cursor")?;
        Ok(Self(at, id, key))
    }

    fn encode(row: &Row) -> Result<String, LedgerError> {
        let at = iso(row.try_get("event_at")?);
        let id: Uuid = row.try_get("session_id")?;
        let key: &str = row.try_get("message_key")?;
        let payload = dumps(&Json::from(&json!([at, id.to_string(), key])), PYTHON)
            .map_err(|_| BAD_CURSOR)?;
        Ok(URL_SAFE.encode(payload))
    }
}

pub(crate) fn iso(at: DateTime<Utc>) -> String {
    let precision = if at.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    at.to_rfc3339_opts(precision, false)
}

// A task owns the event only when its claim is the latest one covering that event.
const EVENT_SCOPE: &str = "
    FROM token_events te
    WHERE ($3::uuid IS NULL OR ((te.project_id IS NULL OR te.project_id = $3) AND EXISTS (
        SELECT 1 FROM sessions s WHERE s.id = te.session_id AND s.project_id = $3
    )))
    AND CASE WHEN $2::boolean THEN te.session_id = $1::uuid ELSE
        te.session_id IN (SELECT session_id FROM task_claim_intervals WHERE task_id = $1)
        AND $1 = (
            SELECT i.task_id FROM task_claim_intervals i
            WHERE i.session_id = te.session_id AND i.claimed_at <= te.event_at
              AND te.event_at < COALESCE(i.released_at, 'infinity'::timestamptz)
            ORDER BY i.claimed_at DESC, i.id DESC LIMIT 1
        )
        AND ($3 IS NULL OR EXISTS (SELECT 1 FROM tasks WHERE id = $1 AND project_id = $3))
    END";

const MESSAGE_KEY: &str = "COALESCE(te.message_id, '#' || te.id::text)";

pub(crate) async fn page(
    client: &Client,
    project: Option<Uuid>,
    session: Option<&str>,
    task: Option<&str>,
    cursor: Option<&str>,
    limit: i64,
) -> Result<Value, LedgerError> {
    let subject = subject(client, session, task, project).await?;
    let cursor = cursor.map(Cursor::decode).transpose()?;
    let after_at = cursor.as_ref().map(|cursor| cursor.0);
    let after_session = cursor.as_ref().map(|cursor| cursor.1);
    let after_key = cursor.as_ref().map(|cursor| cursor.2.as_str());
    let size = limit.clamp(1, 1000);
    let mut rows = client
        .query(
            &format!(
                "SELECT te.event_at, te.session_id, {MESSAGE_KEY} AS message_key,
                    jsonb_build_object(
                        'message_id', te.message_id, 'source', te.source, 'model', te.model,
                        'api_calls', te.api_calls, 'input_tokens', te.input_tokens,
                        'output_tokens', te.output_tokens,
                        'cache_creation_tokens', te.cache_creation_tokens,
                        'cache_read_tokens', te.cache_read_tokens,
                        'agent_id', te.metadata->>'agent_id') AS payload
                 {EVENT_SCOPE}
                 AND ($4::timestamptz IS NULL OR (te.event_at, te.session_id, {MESSAGE_KEY})
                      > ($4, $5::uuid, $6::text))
                 ORDER BY te.event_at, te.session_id, {MESSAGE_KEY} LIMIT $7"
            ),
            &[
                &subject.id(),
                &subject.is_session(),
                &project,
                &after_at,
                &after_session,
                &after_key,
                &(size + 1),
            ],
        )
        .await?;
    let next = if rows.len() > size as usize {
        rows.pop();
        rows.last().map(Cursor::encode).transpose()?
    } else {
        None
    };
    let rows = rows
        .into_iter()
        .map(|row| {
            let payload: Map<String, Value> = match row.try_get::<_, Value>("payload")? {
                Value::Object(object) => object,
                _ => unreachable!("jsonb_build_object always returns an object"),
            };
            let mut out = payload;
            out.insert("event_at".to_owned(), json!(iso(row.try_get("event_at")?)));
            out.insert(
                "session_id".to_owned(),
                json!(row.try_get::<_, Uuid>("session_id")?.to_string()),
            );
            Ok(Value::Object(out))
        })
        .collect::<Result<Vec<_>, tokio_postgres::Error>>()?;
    let totals = totals(client, subject, project).await?;
    let spend = spend::read(client, subject, project, &totals.unkeyed).await?;
    Ok(json!({
        "scope": subject.json(),
        "rows": rows,
        "next_cursor": next,
        "totals": totals.value,
        "spend": {"reported": spend.reported, "unattributed": spend.unattributed},
        "durations": {"active_span_ms": totals.span, "claimed_ms": spend.claimed_ms},
        "attribution_since": spend.since.map(iso),
        "coverage": spend.coverage,
    }))
}

struct Totals {
    value: Value,
    span: Option<i64>,
    unkeyed: std::collections::BTreeMap<String, i64>,
}

async fn totals(
    client: &Client,
    subject: Subject,
    project: Option<Uuid>,
) -> Result<Totals, LedgerError> {
    let mut counters = [0_i64; COUNTERS.len()];
    let mut complete = true;
    let mut sources = Map::new();
    let mut unkeyed = std::collections::BTreeMap::new();
    let mut first: Option<DateTime<Utc>> = None;
    let mut last: Option<DateTime<Utc>> = None;
    let sql = format!(
        "SELECT COUNT(*), COALESCE(SUM(te.api_calls), 0)::bigint,
            COALESCE(SUM(te.input_tokens), 0)::bigint,
            COALESCE(SUM(te.output_tokens), 0)::bigint,
            COALESCE(SUM(te.cache_creation_tokens), 0)::bigint,
            COALESCE(SUM(te.cache_read_tokens), 0)::bigint,
            te.source, COUNT(te.api_calls) = COUNT(*),
            COUNT(*) FILTER (WHERE te.message_id IS NULL),
            MIN(te.event_at), MAX(te.event_at)
         {EVENT_SCOPE} GROUP BY te.source"
    );
    for row in client
        .query(&sql, &[&subject.id(), &subject.is_session(), &project])
        .await?
    {
        let mut source = Map::new();
        for (index, field) in COUNTERS.iter().enumerate() {
            let count: i64 = row.try_get(index)?;
            source.insert((*field).to_owned(), json!(count));
            counters[index] += count;
        }
        let source_complete: bool = row.try_get(7)?;
        complete &= source_complete;
        source.insert("api_calls_complete".to_owned(), json!(source_complete));
        sources.insert(row.try_get(6)?, Value::Object(source));
        unkeyed.insert(row.try_get(6)?, row.try_get(8)?);
        let source_first = row.try_get(9)?;
        let source_last = row.try_get(10)?;
        first = Some(first.map_or(source_first, |first| first.min(source_first)));
        last = Some(last.map_or(source_last, |last| last.max(source_last)));
    }
    let mut value: Map<_, _> = COUNTERS
        .iter()
        .zip(counters)
        .map(|(field, count)| ((*field).to_owned(), json!(count)))
        .collect();
    value.insert("api_calls_complete".to_owned(), json!(complete));
    value.insert("by_source".to_owned(), Value::Object(sources));
    let span = if subject.is_session() {
        first
            .zip(last)
            .map(|(first, last)| (last - first).num_milliseconds())
    } else {
        None
    };
    Ok(Totals {
        value: Value::Object(value),
        span,
        unkeyed,
    })
}
