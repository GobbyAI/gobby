//! Caller-supplied BM25 schemas and parameter-bound keyword queries.

pub use super::fitted::FittedIndex;
use super::{BM25_SCORE_FUNCTION, sanitize_pg_search_query};

#[derive(Clone, Copy)]
pub struct TableSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub columns: &'static [&'static str],
    pub tie_break: &'static [&'static str],
    pub active_column: Option<&'static str>,
}

pub enum Filter<'a> {
    Equals(&'static str, &'a str),
    IsTrue(&'static str),
    IsFalse(&'static str),
    Any(&'a [Filter<'a>]),
    All(&'a [Filter<'a>]),
    EqualsInteger(&'static str, i32),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Bind {
    Text(String),
    Integer(i32),
    Limit(i64),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Statement {
    pub sql: String,
    pub params: Vec<Bind>,
}

pub fn render(
    table: &TableSpec,
    query: &str,
    limit: i64,
    filters: &[Filter<'_>],
    allowed_ids: Option<&[&str]>,
) -> Option<Statement> {
    let query = sanitize_pg_search_query(query);
    if query.is_empty() || allowed_ids.is_some_and(<[&str]>::is_empty) {
        return None;
    }
    let name = identifier(table.name);
    let mut params = Vec::new();
    let columns = table
        .columns
        .iter()
        .map(|column| {
            let parameter = bind(&mut params, Bind::Text(query.clone()));
            format!("{} @@@ {parameter}", identifier(column))
        })
        .collect::<Vec<_>>();
    let mut clauses = vec![format!("({})", columns.join(" OR "))];
    clauses.extend(
        filters
            .iter()
            .map(|filter| render_filter(name, filter, &mut params)),
    );
    if let Some(ids) = allowed_ids {
        let placeholders = ids
            .iter()
            .map(|id| bind(&mut params, Bind::Text((*id).into())))
            .collect::<Vec<_>>();
        clauses.push(format!("{name}.id IN ({})", placeholders.join(", ")));
    }
    if let Some(active) = table.active_column {
        clauses.push(format!("{} IS NULL", identifier(active)));
    }
    let mut order = vec!["score DESC".to_owned()];
    order.extend(
        table
            .tie_break
            .iter()
            .map(|column| format!("{} ASC", identifier(column))),
    );
    let limit = bind(&mut params, Bind::Limit(limit));
    Some(Statement {
        sql: format!(
            "SELECT id, {BM25_SCORE_FUNCTION}(id) AS score FROM {name} WHERE {} ORDER BY {} LIMIT {limit}",
            clauses.join(" AND "),
            order.join(", "),
        ),
        params,
    })
}

fn render_filter(table: &str, filter: &Filter<'_>, params: &mut Vec<Bind>) -> String {
    match filter {
        Filter::Equals(column, value) => {
            format!(
                "{table}.{} = {}",
                identifier(column),
                bind(params, Bind::Text((*value).into()))
            )
        }
        Filter::EqualsInteger(column, value) => {
            format!(
                "{table}.{} = {}",
                identifier(column),
                bind(params, Bind::Integer(*value))
            )
        }
        Filter::IsTrue(column) => format!("{table}.{} IS TRUE", identifier(column)),
        Filter::IsFalse(column) => format!("{table}.{} IS FALSE", identifier(column)),
        Filter::Any(filters) => render_group(table, filters, params, " OR ", "FALSE"),
        Filter::All(filters) => render_group(table, filters, params, " AND ", "TRUE"),
    }
}

fn render_group(
    table: &str,
    filters: &[Filter<'_>],
    params: &mut Vec<Bind>,
    separator: &str,
    empty: &str,
) -> String {
    if filters.is_empty() {
        return empty.to_owned();
    }
    let clauses = filters
        .iter()
        .map(|filter| render_filter(table, filter, params))
        .collect::<Vec<_>>();
    format!("({})", clauses.join(separator))
}

fn identifier(value: &'static str) -> &'static str {
    assert!(
        value
            .bytes()
            .next()
            .is_some_and(|first| first.is_ascii_lowercase() || first == b'_')
    );
    assert!(
        value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    );
    value
}

fn bind(params: &mut Vec<Bind>, value: Bind) -> String {
    params.push(value);
    format!("${}", params.len())
}

pub fn table_for_alias<'a>(specs: &'a [TableSpec], alias: &str) -> Option<&'a TableSpec> {
    specs.iter().find(|spec| spec.aliases.contains(&alias))
}

pub fn normalize_scores(scores: &[f64]) -> Vec<f64> {
    let maximum = scores.iter().copied().fold(0.0, f64::max);
    if maximum == 0.0 {
        return vec![0.0; scores.len()];
    }
    scores.iter().map(|score| score / maximum).collect()
}

#[derive(Debug, PartialEq, Eq)]
pub struct Stats {
    pub backend_type: &'static str,
    pub table: &'static str,
    pub document_count: i64,
    pub fitted: bool,
}

#[cfg(feature = "postgres")]
pub use database::{SearchError, clear, search, stats};
#[cfg(feature = "postgres-pool")]
pub use database::{search_async, search_async_in};

#[cfg(feature = "postgres")]
mod database {
    use super::*;
    use postgres::types::{ToSql, Type};
    use thiserror::Error;
    use uuid::Uuid;

    const SERIAL: &str = "SET LOCAL max_parallel_workers_per_gather = 0";

    #[derive(Debug, Error)]
    pub enum SearchError {
        #[error("Search query could not be parsed: {}. Simplify the query to plain words and retry.", query_repr(.query))]
        Syntax {
            query: String,
            #[source]
            source: postgres::Error,
        },
        #[error(transparent)]
        Database(#[from] postgres::Error),
        #[error(transparent)]
        InvalidId(#[from] uuid::Error),
    }

    fn query_repr(query: &str) -> String {
        let quote = if query.contains('\'') && !query.contains('"') {
            '"'
        } else {
            '\''
        };
        let mut repr = String::from(quote);
        for character in query.chars() {
            match character {
                '\\' => repr.push_str("\\\\"),
                '\n' => repr.push_str("\\n"),
                '\r' => repr.push_str("\\r"),
                '\t' => repr.push_str("\\t"),
                value if value == quote => {
                    repr.push('\\');
                    repr.push(value);
                }
                value if value.is_control() => {
                    if u32::from(value) <= 0xff {
                        repr.push_str(&format!("\\x{:02x}", u32::from(value)));
                    } else {
                        repr.push_str(&format!("\\u{:04x}", u32::from(value)));
                    }
                }
                value => repr.push(value),
            }
        }
        repr.push(quote);
        repr
    }

    fn query_error(query: &str, error: postgres::Error) -> SearchError {
        if error.as_db_error().is_some_and(|db| {
            db.message()
                .to_ascii_lowercase()
                .contains("could not parse query string")
        }) {
            SearchError::Syntax {
                query: query.to_owned(),
                source: error,
            }
        } else {
            SearchError::Database(error)
        }
    }

    fn encode<'a>(
        params: &'a [Bind],
        types: &[Type],
    ) -> Result<Vec<Box<dyn ToSql + Sync + Send + 'a>>, SearchError> {
        params
            .iter()
            .zip(types)
            .map(|(bind, data_type)| {
                let value: Box<dyn ToSql + Sync + Send> = match bind {
                    Bind::Text(text) if *data_type == Type::UUID => {
                        Box::new(Uuid::parse_str(text)?)
                    }
                    Bind::Text(text) => Box::new(text.as_str()),
                    Bind::Integer(value) => Box::new(*value),
                    Bind::Limit(value) => Box::new(*value),
                };
                Ok(value)
            })
            .collect()
    }

    fn map_scores<E>(
        rows: impl IntoIterator<Item = Result<(String, f64), E>>,
    ) -> Result<Vec<(String, f64)>, E> {
        let mut hits = rows.into_iter().collect::<Result<Vec<_>, _>>()?;
        let scores = hits.iter().map(|(_, score)| *score).collect::<Vec<_>>();
        for ((_, score), normalized) in hits.iter_mut().zip(normalize_scores(&scores)) {
            *score = normalized;
        }
        Ok(hits)
    }

    fn projected_sql(statement: &Statement) -> String {
        // UUID and textual row keys both use the same wire representation.
        statement
            .sql
            .replacen("SELECT id,", "SELECT id::text AS keyword_id,", 1)
            .replacen("(id) AS score", "(id)::double precision AS score", 1)
    }

    pub fn search(
        client: &mut postgres::Client,
        table: &TableSpec,
        query: &str,
        limit: i64,
        filters: &[Filter<'_>],
        allowed_ids: Option<&[&str]>,
    ) -> Result<Vec<(String, f64)>, SearchError> {
        let Some(statement) = render(table, query, limit, filters, allowed_ids) else {
            return Ok(Vec::new());
        };
        let mut transaction = client.transaction()?;
        transaction.batch_execute(SERIAL)?;
        let sql = transaction.prepare(&projected_sql(&statement))?;
        let params = encode(&statement.params, sql.params())?;
        let params = params
            .iter()
            .map(|value| value.as_ref() as &(dyn ToSql + Sync))
            .collect::<Vec<_>>();
        let rows = transaction
            .query(&sql, &params)
            .map_err(|error| query_error(query, error))?;
        let hits = map_scores(
            rows.iter()
                .map(|row| Ok::<_, postgres::Error>((row.try_get(0)?, row.try_get(1)?))),
        )?;
        transaction.commit()?;
        Ok(hits)
    }

    #[cfg(feature = "postgres-pool")]
    pub async fn search_async(
        client: &mut tokio_postgres::Client,
        table: &TableSpec,
        query: &str,
        limit: i64,
        filters: &[Filter<'_>],
        allowed_ids: Option<&[&str]>,
    ) -> Result<Vec<(String, f64)>, SearchError> {
        if sanitize_pg_search_query(query).is_empty() || allowed_ids.is_some_and(<[&str]>::is_empty)
        {
            return Ok(Vec::new());
        }
        let transaction = client.transaction().await?;
        let hits = search_async_in(&transaction, table, query, limit, filters, allowed_ids).await?;
        transaction.commit().await?;
        Ok(hits)
    }

    /// Run a keyword query inside the caller's transaction, retaining its read view.
    #[cfg(feature = "postgres-pool")]
    pub async fn search_async_in(
        transaction: &tokio_postgres::Transaction<'_>,
        table: &TableSpec,
        query: &str,
        limit: i64,
        filters: &[Filter<'_>],
        allowed_ids: Option<&[&str]>,
    ) -> Result<Vec<(String, f64)>, SearchError> {
        let Some(statement) = render(table, query, limit, filters, allowed_ids) else {
            return Ok(Vec::new());
        };
        transaction.batch_execute(SERIAL).await?;
        let sql = transaction.prepare(&projected_sql(&statement)).await?;
        let params = encode(&statement.params, sql.params())?;
        let params = params
            .iter()
            .map(|value| value.as_ref() as &(dyn ToSql + Sync))
            .collect::<Vec<_>>();
        let rows = transaction
            .query(&sql, &params)
            .await
            .map_err(|error| query_error(query, error))?;
        map_scores(
            rows.iter()
                .map(|row| Ok::<_, postgres::Error>((row.try_get(0)?, row.try_get(1)?))),
        )
        .map_err(SearchError::from)
    }

    pub fn stats(client: &mut postgres::Client, table: &TableSpec) -> Stats {
        let sql = format!("SELECT count(*) FROM {}", identifier(table.name));
        let document_count = client
            .query_one(&sql, &[])
            .and_then(|row| row.try_get(0))
            .unwrap_or(0);
        Stats {
            backend_type: "pg_search_bm25",
            table: table.name,
            document_count,
            fitted: true,
        }
    }

    /// The relational backend owns no mutable index state.
    pub fn clear() {}
}
