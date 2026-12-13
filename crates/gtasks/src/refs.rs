//! Task lookup interfaces and a scope-aware candidate classifier.

use std::pin::Pin;

use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Error, Row};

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
