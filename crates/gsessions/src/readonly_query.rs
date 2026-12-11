//! `query_readonly`: one read-only, row-capped SELECT over the daemon database, ported
//! from Python's `mcp_proxy/tools/sessions/_readonly_query.py`.
//!
//! The transaction is READ ONLY with bounded statements and lock waits, and the statement
//! runs as `gobby_query_readonly` (migration 482). That role holds column-level SELECT on
//! public base tables only: nothing on views, credential tables or credential columns.
//! Any failure before the caller's statement ends the call. Nothing retries in a wider role.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, PoolError};
use serde_json::{Map, Value, json};
use tokio_postgres::error::{DbError, ErrorPosition};
use tokio_postgres::types::{ToSql, Type};
use tokio_postgres::{GenericClient, IsolationLevel};

use crate::owner::internal;
use crate::readonly_guard::{
    CREDENTIAL_COLUMN_PATTERNS, Catalog, StatementDecision, classify_statement, name_refusal,
    single_statement,
};
use crate::readonly_params::{Param, bind};
use crate::readonly_values::column_value;

pub(crate) const DEFAULT_ROW_LIMIT: i64 = 200;
const MAX_ROW_LIMIT: i64 = 2000;

/// Five seconds for statements and lock waits, or the session's own bound if it is tighter.
/// Zero means no bound, and `pg_settings` gives both in milliseconds.
const BOUNDS: &str = "
    SELECT set_config(name, LEAST(5000, NULLIF(setting::bigint, 0))::text, true)
    FROM pg_settings WHERE name IN ('statement_timeout', 'lock_timeout')";
/// The guard reads plain strings with `standard_conforming_strings` on, so it is pinned.
/// The value reader takes dates in ISO and bytea in hex, so those are pinned too (ruling
/// acb4ba35). `DateStyle = ISO` keeps the inherited field order for input.
const QUERY_ROLE: &str = "SET LOCAL ROLE gobby_query_readonly; \
     SET LOCAL standard_conforming_strings = on; \
     SET LOCAL DateStyle = ISO; SET LOCAL bytea_output = hex";

const CREDENTIAL_COLUMNS: &str = "
    SELECT table_name::text, column_name::text FROM information_schema.columns
    WHERE table_schema NOT IN ('pg_catalog', 'information_schema')
    AND column_name ILIKE ANY($1::text[])";
const OUTSIDE_FUNCTIONS: &str = "
    SELECT DISTINCT p.proname::text FROM pg_proc p
    JOIN pg_namespace n ON n.oid = p.pronamespace
    WHERE n.nspname <> 'pg_catalog'";
const RESERVED_WORDS: &str = "SELECT word::text FROM pg_get_keywords() WHERE catcode = 'R'";

/// Why a query returned no rows.
#[derive(Debug)]
pub(crate) enum QueryError {
    /// The guard refused the statement.
    Refused(String),
    /// A `psycopg.Error` in Python, with its text.
    Failed(String),
    /// Any other exception in Python, which leaves the tool as an internal error.
    Escaped(&'static str),
}

impl From<tokio_postgres::Error> for QueryError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Failed(error_text(&error, None))
    }
}

/// Runs one bounded read-only query. Refusals and failed queries answer `success: false`.
pub async fn query_readonly(
    pool: &Pool,
    sql: &str,
    params: &[Value],
    limit: Option<&Value>,
) -> Result<Value, DomainError> {
    let limit = match limit {
        None => DEFAULT_ROW_LIMIT,
        Some(Value::Number(limit)) if !limit.is_f64() => limit
            .as_i64()
            .map_or(MAX_ROW_LIMIT, |limit| limit.clamp(1, MAX_ROW_LIMIT)),
        Some(_) => return Ok(failure("limit must be an integer", "invalid_query")),
    };
    match run(pool, sql, params, limit).await {
        Ok(rows) => Ok(json!({"success": true, "rows": rows, "limit": limit})),
        Err(QueryError::Refused(message)) => Ok(failure(&message, "query_refused")),
        Err(QueryError::Failed(message)) => {
            Ok(failure(&format!("Query failed: {message}"), "query_failed"))
        }
        Err(QueryError::Escaped(message)) => Err(internal("read-only query", message)),
    }
}

fn failure(error: &str, code: &str) -> Value {
    json!({"success": false, "error": error, "error_code": code})
}

async fn run(
    pool: &Pool,
    sql: &str,
    params: &[Value],
    limit: i64,
) -> Result<Vec<Value>, QueryError> {
    if let StatementDecision::Refused(message) = classify_statement(sql) {
        return Err(QueryError::Refused(message.to_owned()));
    }
    let statement = single_statement(sql);
    let mut client = pool.get().await.map_err(|error| match error {
        PoolError::RuntimeRoleUnavailable { .. } => {
            QueryError::Escaped("the pooled session cannot take its runtime role")
        }
        error => QueryError::Failed(error.to_string()),
    })?;
    // Dropped on any early return, the transaction rolls back, and the pool's next checkout
    // of this connection restores and verifies its role.
    let transaction = client
        .build_transaction()
        .isolation_level(IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()
        .await?;
    transaction.batch_execute(BOUNDS).await?;
    let catalog = load_catalog(&*transaction).await?;
    if let Some(message) = name_refusal(statement, params, &catalog) {
        return Err(QueryError::Refused(message));
    }
    transaction.batch_execute(QUERY_ROLE).await?;
    let wrapped = format!("SELECT * FROM (\n{statement}\n) AS readonly_result LIMIT {limit}");
    let (wrapped, params) = bind(&wrapped, params)?;
    // Binding changes the text: `$%s$` becomes `$$1$`, which opens a dollar quote. So the
    // names are judged again in the text the server reads.
    if let Some(message) = name_refusal(&wrapped, &[], &catalog) {
        return Err(QueryError::Refused(message));
    }
    let rows = read(&*transaction, &wrapped, &params).await?;
    transaction.commit().await?;
    Ok(rows)
}

async fn load_catalog(client: &impl GenericClient) -> Result<Catalog, QueryError> {
    let patterns = CREDENTIAL_COLUMN_PATTERNS.as_slice();
    let mut credentials = Vec::new();
    for row in client.query(CREDENTIAL_COLUMNS, &[&patterns]).await? {
        credentials.push(row.try_get(0)?);
        credentials.push(row.try_get(1)?);
    }
    let mut names = Vec::new();
    for sql in [OUTSIDE_FUNCTIONS, RESERVED_WORDS] {
        let rows = client.query(sql, &[]).await?;
        let column: Result<Vec<String>, _> = rows.iter().map(|row| row.try_get(0)).collect();
        names.push(column?);
    }
    let keywords = names.pop().unwrap_or_default();
    let functions = names.pop().unwrap_or_default();
    Ok(Catalog::new(credentials, functions, keywords))
}

/// Runs the wrapped statement and converts its rows.
///
/// The statement is first prepared as Python sends it, which gives the column names and
/// types and Python's error positions. It then runs inside a SELECT that reads every column
/// as text. Positional aliases keep repeated column names legal.
async fn read(
    client: &impl GenericClient,
    wrapped: &str,
    params: &[Param],
) -> Result<Vec<Value>, QueryError> {
    let types: Vec<Type> = params.iter().map(|param| param.ty.clone()).collect();
    let described = client
        .prepare_typed(wrapped, &types)
        .await
        .map_err(|error| QueryError::Failed(error_text(&error, Some(wrapped))))?;
    let columns = described.columns();
    let aliases: Vec<String> = (0..columns.len())
        .map(|index| format!("c{index}"))
        .collect();
    let selected: Vec<String> = columns
        .iter()
        .zip(&aliases)
        .map(|(column, alias)| {
            // The cast to text trims a padded char(n), and the plain value is text already.
            let cast = if *column.type_() == Type::BPCHAR {
                ""
            } else {
                "::text"
            };
            format!("{alias}{cast}")
        })
        .collect();
    let alias_list = match aliases.is_empty() {
        true => String::new(),
        false => format!("({})", aliases.join(", ")),
    };
    let as_text = format!(
        "SELECT {} FROM (\n{wrapped}\n) AS readonly_text{alias_list}",
        selected.join(", ")
    );
    let as_text = client.prepare_typed(&as_text, &types).await?;
    let values: Vec<&(dyn ToSql + Sync)> = params.iter().map(|param| param as _).collect();
    let rows = client.query(&as_text, &values).await?;
    // psycopg loads intervals only in the default style. The text alone cannot tell: `12:00:00`
    // is the same in two of them.
    let intervals_load = !columns
        .iter()
        .any(|column| *column.type_() == Type::INTERVAL)
        || client
            .query_one("SELECT current_setting('IntervalStyle') = 'postgres'", &[])
            .await?
            .try_get(0)?;
    rows.iter()
        .map(|row| {
            let mut object = Map::new();
            for (index, column) in columns.iter().enumerate() {
                let value = match row.try_get::<_, Option<&str>>(index)? {
                    Some(_) if *column.type_() == Type::INTERVAL && !intervals_load => {
                        // A NotImplementedError in Python, which its handler does not catch.
                        return Err(QueryError::Escaped(
                            "an interval is not in the postgres IntervalStyle",
                        ));
                    }
                    Some(text) => column_value(column.type_(), text)?,
                    None => Value::Null,
                };
                // A repeated name keeps its first place and its last value.
                object.insert(column.name().to_owned(), value);
            }
            Ok(Value::Object(object))
        })
        .collect()
}

/// The text of a `psycopg.Error`: libpq's message without its severity. `sql` is the
/// statement a reported position counts into.
pub(crate) fn error_text(error: &tokio_postgres::Error, sql: Option<&str>) -> String {
    let Some(error) = error.as_db_error() else {
        return error.to_string();
    };
    server_text(error, sql)
}

fn server_text(error: &DbError, sql: Option<&str>) -> String {
    let mut text = format!("{}\n", error.message());
    let mut internal_query = None;
    match error.position() {
        Some(ErrorPosition::Original(position)) => {
            if let Some(sql) = sql {
                text.push_str(&position_lines(sql, *position as usize));
            }
        }
        Some(ErrorPosition::Internal { position, query }) => {
            text.push_str(&position_lines(query, *position as usize));
            internal_query = Some(query.as_str());
        }
        None => {}
    }
    for (label, value) in [
        ("DETAIL", error.detail()),
        ("HINT", error.hint()),
        ("QUERY", internal_query),
        ("CONTEXT", error.where_()),
    ] {
        if let Some(value) = value {
            text.push_str(&format!("{label}:  {value}\n"));
        }
    }
    text.trim().to_owned()
}

/// libpq's `LINE n:` excerpt and caret for a 1-based character position
/// (`reportErrorPosition` in fe-protocol3.c).
fn position_lines(sql: &str, position: usize) -> String {
    const DISPLAY_SIZE: usize = 60;
    const MIN_RIGHT_CUT: usize = 10;
    let chars: Vec<char> = sql.chars().collect();
    let Some(at) = position.checked_sub(1).filter(|&at| at <= chars.len()) else {
        return String::new();
    };
    let is_break = |char: &char| matches!(char, '\n' | '\r');
    let mut line = 1;
    let mut begin = 0;
    for index in (0..at).filter(|&index| is_break(&chars[index])) {
        if chars[index] == '\r' || index == 0 || chars[index - 1] != '\r' {
            line += 1;
        }
        begin = index + 1;
    }
    let mut end = chars[at..]
        .iter()
        .position(is_break)
        .map_or(chars.len(), |length| at + length);
    let (mut cut_left, mut cut_right) = ("", "");
    if end - begin > DISPLAY_SIZE {
        if begin + DISPLAY_SIZE >= at + MIN_RIGHT_CUT {
            end = begin + DISPLAY_SIZE;
            cut_right = "...";
        } else {
            if at + MIN_RIGHT_CUT < end {
                end = at + MIN_RIGHT_CUT;
                cut_right = "...";
            }
            if end - begin > DISPLAY_SIZE {
                begin = end - DISPLAY_SIZE;
                cut_left = "...";
            }
        }
    }
    let excerpt: String = chars[begin..end]
        .iter()
        .map(|&char| if char == '\t' { ' ' } else { char })
        .collect();
    let prefix = format!("LINE {line}: {cut_left}");
    let indent = " ".repeat(prefix.len() + at - begin);
    format!("{prefix}{excerpt}{cut_right}\n{indent}^\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_positions_print_as_libpq_prints_them() {
        assert_eq!(
            position_lines("SELECT * FROM (\nSELECT\tnope\n) AS r", 24),
            "LINE 2: SELECT nope\n               ^\n"
        );
        let long = format!("SELECT {}", "x".repeat(100));
        assert_eq!(
            position_lines(&long, 1),
            format!("LINE 1: SELECT {}...\n        ^\n", "x".repeat(53))
        );
        assert_eq!(
            position_lines(&long, 81),
            format!("LINE 1: ...{}...\n{}^\n", "x".repeat(60), " ".repeat(61))
        );
        assert_eq!(position_lines("SELECT 1", 0), "");
        assert_eq!(position_lines("SELECT 1", 99), "");
    }
}
