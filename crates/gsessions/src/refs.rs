//! Session reference resolution, ported from Python's
//! `session_resolution.resolve_session_reference`.
//!
//! Each Python `ValueError` branch maps to a variant: an empty reference, a
//! qualified sequence with no row and every other miss are `NotFound`; an unknown
//! qualifying project is `UnknownProject`; a `#N` without project context is
//! `ProjectRequired`; and an ambiguous external ID or prefix is `Ambiguous`.
//!
//! The front door's admission resolver follows the same Python function but
//! collapses every miss into one unresolved answer on a plain client, and it sits
//! in the daemon above this crate, so Sessions keeps its own transaction-scoped
//! port with the outcomes its transports map.

use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum SessionReference {
    Found(Uuid),
    NotFound,
    UnknownProject(String),
    ProjectRequired,
    Ambiguous(Vec<Uuid>),
}

/// Resolve `#N`, `<project>#N`, `N`, a UUID or a prefix to a session's primary
/// key. `project_id` scopes `#N` lookups (and is required for them) and the
/// external ID fallbacks; ID prefixes and qualified references ignore it.
pub async fn resolve_session_ref(
    tx: &Transaction<'_>,
    reference: &str,
    project_id: Option<Uuid>,
) -> Result<SessionReference, TransactionError> {
    if reference.is_empty() {
        return Ok(SessionReference::NotFound);
    }

    if let Some((project_ref, sequence)) = qualified(reference) {
        let Some(project) = resolve_project(tx, project_ref).await? else {
            return Ok(SessionReference::UnknownProject(project_ref.to_owned()));
        };
        return by_sequence(tx, project, sequence).await;
    }

    let hashed = reference.strip_prefix('#');
    let sequence = hashed.unwrap_or(reference);
    if is_digits(sequence) {
        // A bare numeric ref of eight or more digits is first an ID prefix.
        if hashed.is_none() && sequence.len() >= 8 {
            let ids = ids(
                tx,
                r"SELECT id FROM sessions WHERE id::text LIKE $1 ESCAPE '\' LIMIT 2",
                &[&like_prefix(sequence)],
            )
            .await?;
            if let [id] = ids[..] {
                return Ok(SessionReference::Found(id));
            }
        }
        let Some(project) = project_id else {
            return Ok(SessionReference::ProjectRequired);
        };
        return by_sequence(tx, project, sequence).await;
    }

    if let Some(canonical) = python_uuid(reference) {
        if let Some(row) = tx
            .query_opt("SELECT id FROM sessions WHERE id = $1", &[&canonical])
            .await?
        {
            return Ok(SessionReference::Found(read_id(&row)?));
        }
        let external = canonical.to_string();
        let ids =
            match project_id {
                Some(project) => ids(
                    tx,
                    "SELECT id FROM sessions WHERE external_id = $1 AND project_id = $2 LIMIT 5",
                    &[&external, &project],
                )
                .await?,
                None => {
                    ids(
                        tx,
                        "SELECT id FROM sessions WHERE external_id = $1 LIMIT 5",
                        &[&external],
                    )
                    .await?
                }
            };
        return Ok(one_or_ambiguous(ids));
    }

    let prefix = like_prefix(reference);
    let ids_by_prefix = ids(
        tx,
        r"SELECT id FROM sessions WHERE id::text LIKE $1 ESCAPE '\' LIMIT 5",
        &[&prefix],
    )
    .await?;
    if !ids_by_prefix.is_empty() {
        return Ok(one_or_ambiguous(ids_by_prefix));
    }
    let ids = match project_id {
        Some(project) => {
            ids(
                tx,
                r"SELECT id FROM sessions
                  WHERE external_id LIKE $1 ESCAPE '\' AND project_id = $2 LIMIT 5",
                &[&prefix, &project],
            )
            .await?
        }
        None => {
            ids(
                tx,
                r"SELECT id FROM sessions WHERE external_id LIKE $1 ESCAPE '\' LIMIT 5",
                &[&prefix],
            )
            .await?
        }
    };
    Ok(one_or_ambiguous(ids))
}

/// Python's `^(?P<project>[^#\s].*)#(?P<seq>[0-9]+)$` under `fullmatch`: the
/// project part is everything before the last `#`, starts with neither `#` nor
/// whitespace, and holds no line break (`.` does not match one).
fn qualified(reference: &str) -> Option<(&str, &str)> {
    let (project, sequence) = reference.rsplit_once('#')?;
    let first = project.chars().next()?;
    if first == '#' || first.is_whitespace() || project.contains('\n') || !is_digits(sequence) {
        return None;
    }
    Some((project, sequence))
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Python's `uuid.UUID(str(value))`: `urn:` and `uuid:` removed, surrounding
/// braces stripped, hyphens removed anywhere, then exactly 32 hex digits.
fn python_uuid(reference: &str) -> Option<Uuid> {
    let text = reference.replace("urn:", "").replace("uuid:", "");
    let hex: String = text
        .trim_matches(|c| c == '{' || c == '}')
        .chars()
        .filter(|&c| c != '-')
        .collect();
    if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Uuid::try_parse(&hex).ok()
}

/// A LIKE pattern matching `prefix` literally, then anything.
fn like_prefix(prefix: &str) -> String {
    let escaped = prefix
        .replace('\\', r"\\")
        .replace('%', r"\%")
        .replace('_', r"\_");
    format!("{escaped}%")
}

/// An active project by UUID, then by name, as Python's `_resolve_project_id`. The
/// UUID lookup passes the reference as written, so a spelling Python's `uuid.UUID`
/// takes and PostgreSQL's uuid input refuses is a failing statement, as in Python.
async fn resolve_project(
    tx: &Transaction<'_>,
    project_ref: &str,
) -> Result<Option<Uuid>, TransactionError> {
    if python_uuid(project_ref).is_some()
        && let Some(row) = tx
            .query_opt(
                "SELECT id FROM projects WHERE id = $1::text::uuid AND deleted_at IS NULL",
                &[&project_ref],
            )
            .await?
    {
        return Ok(Some(read_id(&row)?));
    }
    let row = tx
        .query_opt(
            "SELECT id FROM projects WHERE name = $1 AND deleted_at IS NULL LIMIT 1",
            &[&project_ref],
        )
        .await?;
    row.as_ref().map(read_id).transpose()
}

/// The session numbered `sequence` in `project`. A number past every stored
/// sequence matches nothing, as in Python.
async fn by_sequence(
    tx: &Transaction<'_>,
    project: Uuid,
    sequence: &str,
) -> Result<SessionReference, TransactionError> {
    let Ok(sequence) = sequence.parse::<i64>() else {
        return Ok(SessionReference::NotFound);
    };
    let row = tx
        .query_opt(
            "SELECT id FROM sessions WHERE project_id = $1 AND seq_num = $2::bigint LIMIT 1",
            &[&project, &sequence],
        )
        .await?;
    Ok(match row {
        Some(row) => SessionReference::Found(read_id(&row)?),
        None => SessionReference::NotFound,
    })
}

async fn ids(
    tx: &Transaction<'_>,
    statement: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Result<Vec<Uuid>, TransactionError> {
    tx.query(statement, params)
        .await?
        .iter()
        .map(read_id)
        .collect()
}

fn read_id(row: &tokio_postgres::Row) -> Result<Uuid, TransactionError> {
    Ok(row.try_get(0).map_err(RowError::from)?)
}

fn one_or_ambiguous(mut ids: Vec<Uuid>) -> SessionReference {
    match ids.len() {
        0 => SessionReference::NotFound,
        1 => SessionReference::Found(ids.remove(0)),
        _ => SessionReference::Ambiguous(ids),
    }
}
