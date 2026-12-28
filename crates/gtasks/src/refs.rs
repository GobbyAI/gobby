//! Task lookup interfaces and a scope-aware candidate classifier.

use std::pin::Pin;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::session_ref::{py_int, py_isdigit};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Error, Row};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum ScopedRefResolution<T> {
    Found(T),
    NotFound,
    OutsideProject,
    Ambiguous(Vec<T>),
}

pub fn resolve_scoped_ref<T>(
    candidates: impl IntoIterator<Item = T>,
    project: Option<&str>,
    project_of: impl Fn(&T) -> &str,
) -> ScopedRefResolution<T> {
    let mut saw_foreign = false;
    let mut eligible = Vec::new();
    for candidate in candidates {
        if project.is_none_or(|project| project_of(&candidate) == project) {
            eligible.push(candidate);
        } else {
            saw_foreign = true;
        }
    }
    match eligible.len() {
        0 if saw_foreign => ScopedRefResolution::OutsideProject,
        0 => ScopedRefResolution::NotFound,
        1 => ScopedRefResolution::Found(eligible.remove(0)),
        _ => ScopedRefResolution::Ambiguous(eligible),
    }
}

pub async fn resolve_task_reference(
    client: &Client,
    reference: &str,
    project: &str,
) -> Result<ScopedRefResolution<String>, Error> {
    resolve_task_reference_with(
        client,
        |client, statement, params| Box::pin(client.query(statement, params)),
        reference,
        project,
    )
    .await
}

/// The rows of one query. Boxed as `Send`, because the compiler cannot prove that of an
/// `AsyncFn`'s future in a spawned call.
pub type QueryRows<'a, E> = Pin<Box<dyn Future<Output = Result<Vec<Row>, E>> + Send + 'a>>;

/// [`resolve_task_reference`] on any connection, such as an open transaction, through its `query`.
pub async fn resolve_task_reference_with<C, E: From<Error>>(
    connection: &C,
    query: impl for<'a> Fn(&'a C, &'a str, &'a [&'a (dyn ToSql + Sync)]) -> QueryRows<'a, E>,
    reference: &str,
    project: &str,
) -> Result<ScopedRefResolution<String>, E> {
    const SEQUENCE: &str = "SELECT id::text, project_id::text FROM tasks
        WHERE project_id = $1::text::uuid AND seq_num = $2";
    const PATH: &str = "SELECT id::text, project_id::text FROM tasks
        WHERE project_id = $1::text::uuid AND path_cache = $2";
    const ID: &str = "SELECT id::text, project_id::text FROM tasks WHERE id = $1::text::uuid";

    let digits = |part: &str| !part.is_empty() && part.chars().all(|c| c.is_numeric());
    let rows = if let Some((qualifier, sequence)) = reference
        .split_once('#')
        .or_else(|| digits(reference).then_some(("", reference)))
    {
        let Ok(sequence) = sequence.trim().parse::<i32>() else {
            return Ok(ScopedRefResolution::NotFound);
        };
        if sequence <= 0 {
            return Ok(ScopedRefResolution::NotFound);
        }
        if !qualifier.is_empty() {
            let rows = query(
                connection,
                "SELECT name FROM projects WHERE id = $1::text::uuid",
                &[&project],
            )
            .await?;
            let Some(row) = rows.first() else {
                return Ok(ScopedRefResolution::NotFound);
            };
            if qualifier != row.try_get::<_, &str>(0)? {
                return Ok(ScopedRefResolution::OutsideProject);
            }
        }
        query(connection, SEQUENCE, &[&project, &sequence]).await?
    } else if reference.contains('.') && reference.split('.').all(digits) {
        query(connection, PATH, &[&project, &reference]).await?
    } else if reference.split('-').count() == 5 {
        query(connection, ID, &[&reference]).await?
    } else {
        return Ok(ScopedRefResolution::NotFound);
    };

    let matches = rows
        .into_iter()
        .map(|row| Ok((row.try_get::<_, String>(0)?, row.try_get::<_, String>(1)?)))
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(
        match resolve_scoped_ref(matches, Some(project), |(_, project)| project) {
            ScopedRefResolution::Found((id, _)) => ScopedRefResolution::Found(id),
            ScopedRefResolution::Ambiguous(rows) => {
                ScopedRefResolution::Ambiguous(rows.into_iter().map(|(id, _)| id).collect())
            }
            ScopedRefResolution::NotFound => ScopedRefResolution::NotFound,
            ScopedRefResolution::OutsideProject => ScopedRefResolution::OutsideProject,
        },
    )
}

/// Python `int(text)` for the text after a reference's `#`: surrounding whitespace, an
/// optional sign and single underscores between digits of any script.
pub(crate) fn python_int(text: &str) -> Option<i64> {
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
    resolve_mcp_task_reference_with(
        client,
        |client, statement, params| Box::pin(client.query(statement, params)),
        reference,
        project,
    )
    .await
}

/// Resolve a task reference using the same snapshot as the caller's admission.
pub async fn resolve_mcp_task_reference_in(
    tx: &Transaction<'_>,
    reference: &str,
    project: &str,
) -> Result<Result<String, String>, TransactionError> {
    resolve_mcp_task_reference_with(
        tx,
        |tx, statement, params| Box::pin(tx.query(statement, params)),
        reference,
        Some(project),
    )
    .await
}

/// [`resolve_mcp_task_reference`] on any connection, such as an open transaction, through its
/// `query`.
pub(crate) async fn resolve_mcp_task_reference_with<C, E: From<Error>>(
    connection: &C,
    query: impl for<'a> Fn(&'a C, &'a str, &'a [&'a (dyn ToSql + Sync)]) -> QueryRows<'a, E>,
    reference: &str,
    project: Option<&str>,
) -> Result<Result<String, String>, E> {
    if let Some(project) = project.filter(|project| !project.is_empty())
        && is_scoped_reference(reference)
    {
        return if py_isdigit(reference) {
            scoped_reference_with(connection, query, &format!("#{reference}"), project).await
        } else {
            scoped_reference_with(connection, query, reference, project).await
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
    let found = query(connection, "SELECT 1 FROM tasks WHERE id = $1", &[&id]).await?;
    Ok(match found.first() {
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
    scoped_reference_with(
        client,
        |client, statement, params| Box::pin(client.query(statement, params)),
        reference,
        project,
    )
    .await
}

async fn scoped_reference_with<C, E: From<Error>>(
    connection: &C,
    query: impl for<'a> Fn(&'a C, &'a str, &'a [&'a (dyn ToSql + Sync)]) -> QueryRows<'a, E>,
    reference: &str,
    project: &str,
) -> Result<Result<String, String>, E> {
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
            let name = query(
                connection,
                "SELECT name FROM projects WHERE id = $1::text::uuid",
                &[&project],
            )
            .await?
            .first()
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
        let rows = query(
            connection,
            "SELECT id::text FROM tasks WHERE project_id = $1::text::uuid AND seq_num = $2::bigint",
            &[&project, &sequence],
        )
        .await?;
        return Ok(match rows.first() {
            Some(row) => Ok(row.try_get(0)?),
            None => Err(format!("Task {reference} not found in project")),
        });
    }
    let rows = query(
        connection,
        "SELECT id::text FROM tasks WHERE project_id = $1::text::uuid AND path_cache = $2",
        &[&project, &reference],
    )
    .await?;
    Ok(match rows.first() {
        Some(row) => Ok(row.try_get(0)?),
        None => Err(format!("Task with path '{reference}' not found in project")),
    })
}
