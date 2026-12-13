//! Task lookup interfaces and a scope-aware candidate classifier.

use tokio_postgres::{Client, Error};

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
            let Some(row) = client
                .query_opt(
                    "SELECT name FROM projects WHERE id = $1::text::uuid",
                    &[&project],
                )
                .await?
            else {
                return Ok(ScopedRefResolution::NotFound);
            };
            if qualifier != row.try_get::<_, &str>(0)? {
                return Ok(ScopedRefResolution::OutsideProject);
            }
        }
        client.query(SEQUENCE, &[&project, &sequence]).await?
    } else if reference.contains('.') && reference.split('.').all(digits) {
        client.query(PATH, &[&project, &reference]).await?
    } else if reference.split('-').count() == 5 {
        client.query(ID, &[&reference]).await?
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
