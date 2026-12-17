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
//! port with the outcomes its transports map. Parsing, scope and candidate reads
//! are its own; `gobby_tasks::refs::resolve_scoped_ref` classifies the candidates.

use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use gobby_core::session_ref::{py_int, py_isdigit};
use gobby_tasks::refs::{ScopedRefResolution, resolve_scoped_ref};
use uuid::Uuid;

#[derive(Debug, PartialEq, Eq)]
pub enum SessionReference {
    Found(Uuid),
    NotFound,
    UnknownProject(String),
    ProjectRequired,
    Ambiguous(Vec<Uuid>),
}

impl SessionReference {
    /// The session, or the text of Python's `ValueError` for `reference` in `project_id`.
    pub(crate) fn or_python_error(
        self,
        reference: &str,
        project_id: Option<Uuid>,
    ) -> Result<Uuid, String> {
        // Python prints the parsed number, without leading zeros.
        let number = |digits: &str| match digits.trim_start_matches('0') {
            "" => "0".to_owned(),
            digits => digits.to_owned(),
        };
        let sequence = reference.strip_prefix('#').unwrap_or(reference);
        Err(match self {
            Self::Found(id) => return Ok(id),
            Self::NotFound if reference.is_empty() => "Empty session reference".to_owned(),
            Self::NotFound => match qualified(reference) {
                Some((project, sequence)) => format!(
                    "Session #{} not found in project '{project}'",
                    number(sequence)
                ),
                None if is_digits(sequence) => format!(
                    "Session #{} not found in project. #N refs are project-scoped; \
                     address a session in another project as '<project>#N' \
                     (project name or UUID) or by its full session UUID.",
                    number(sequence)
                ),
                None => format!("Session '{reference}' not found"),
            },
            Self::UnknownProject(project) => {
                format!("Cannot resolve session '{reference}': project '{project}' not found")
            }
            Self::ProjectRequired => format!(
                "Cannot resolve session #{}: project context is required for #N lookups. \
                 Pass a full UUID or ensure project context is set.",
                number(sequence)
            ),
            Self::Ambiguous(ids) => {
                let shown: Vec<_> = ids.iter().take(3).map(Uuid::to_string).collect();
                let shown = shown.join(", ");
                let uuid = python_uuid(reference).is_some();
                if !uuid && ids.iter().all(|id| id.to_string().starts_with(reference)) {
                    return Err(format!(
                        "Ambiguous session '{reference}' matches: {shown}..."
                    ));
                }
                let (kind, matched) = if uuid {
                    ("reference", "external_id matches")
                } else {
                    ("prefix", "external_id prefix matches")
                };
                let scope = project_id.map_or_else(
                    || "database".to_owned(),
                    |project| format!("project {project}"),
                );
                let suffix = if ids.len() > 3 { "..." } else { "" };
                format!(
                    "Ambiguous session {kind} '{reference}' — {matched} {} sessions in {scope} \
                     (ids: {shown}{suffix}). Pass the primary-key UUID to disambiguate.",
                    ids.len()
                )
            }
        })
    }
}

/// Resolve `#N`, `<project>#N`, `N`, a UUID or a prefix to a session's primary
/// key. `project_id` scopes `#N` lookups (and is required for them) and the
/// external ID fallbacks; ID prefixes and qualified references ignore it.
pub async fn resolve_session_ref(
    tx: &Transaction<'_>,
    reference: &str,
    project_id: Option<Uuid>,
) -> Result<SessionReference, TransactionError> {
    resolve_session_ref_inner(tx, reference, project_id, None).await
}

/// Resolve a wrapper originator with every session lookup confined to its project.
pub async fn resolve_session_ref_in_project(
    tx: &Transaction<'_>,
    reference: &str,
    project: Uuid,
) -> Result<SessionReference, TransactionError> {
    resolve_session_ref_inner(tx, reference, Some(project), Some(project)).await
}

async fn resolve_session_ref_inner(
    tx: &Transaction<'_>,
    reference: &str,
    project_id: Option<Uuid>,
    bound_project: Option<Uuid>,
) -> Result<SessionReference, TransactionError> {
    if reference.is_empty() {
        return Ok(SessionReference::NotFound);
    }

    if let Some((project_ref, sequence)) = qualified(reference) {
        let Some(project) = resolve_project(tx, project_ref).await? else {
            return Ok(SessionReference::UnknownProject(project_ref.to_owned()));
        };
        if bound_project.is_some_and(|bound| bound != project) {
            return Ok(SessionReference::NotFound);
        }
        return by_sequence(tx, project, sequence).await;
    }

    let hashed = reference.strip_prefix('#');
    let sequence = hashed.unwrap_or(reference);
    if py_isdigit(sequence) {
        // A bare numeric ref of eight or more digits is first an ID prefix.
        if hashed.is_none() && sequence.chars().count() >= 8 {
            let by_id = classify(
                tx,
                r"SELECT id, project_id::text FROM sessions
                  WHERE id::text LIKE $1 ESCAPE '\'
                    AND ($2::uuid IS NULL OR project_id = $2) LIMIT 2",
                &[&like_prefix(sequence), &bound_project],
                bound_project,
            )
            .await?;
            if let SessionReference::Found(_) = by_id {
                return Ok(by_id);
            }
        }
        let Ok(sequence) = py_int(sequence) else {
            return Ok(SessionReference::NotFound);
        };
        let Some(project) = project_id else {
            return Ok(SessionReference::ProjectRequired);
        };
        return by_sequence(tx, project, &sequence).await;
    }

    if let Some(canonical) = python_uuid(reference) {
        let by_id = classify(
            tx,
            "SELECT id, project_id::text FROM sessions
             WHERE id = $1 AND ($2::uuid IS NULL OR project_id = $2)",
            &[&canonical, &bound_project],
            bound_project,
        )
        .await?;
        if by_id != SessionReference::NotFound {
            return Ok(by_id);
        }
        return classify(
            tx,
            "SELECT id, project_id::text FROM sessions
             WHERE external_id = $1 AND ($2::uuid IS NULL OR project_id = $2) LIMIT 5",
            &[&canonical.to_string(), &project_id],
            project_id,
        )
        .await;
    }

    let prefix = like_prefix(reference);
    let by_id = classify(
        tx,
        r"SELECT id, project_id::text FROM sessions
          WHERE id::text LIKE $1 ESCAPE '\'
            AND ($2::uuid IS NULL OR project_id = $2) LIMIT 5",
        &[&prefix, &bound_project],
        bound_project,
    )
    .await?;
    if by_id != SessionReference::NotFound {
        return Ok(by_id);
    }
    classify(
        tx,
        r"SELECT id, project_id::text FROM sessions
          WHERE external_id LIKE $1 ESCAPE '\' AND ($2::uuid IS NULL OR project_id = $2) LIMIT 5",
        &[&prefix, &project_id],
        project_id,
    )
    .await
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
pub(crate) fn python_uuid(reference: &str) -> Option<Uuid> {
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
pub(crate) async fn resolve_project(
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
    classify(
        tx,
        "SELECT id, project_id::text FROM sessions
         WHERE project_id = $1 AND seq_num = $2::bigint LIMIT 1",
        &[&project, &sequence],
        Some(project),
    )
    .await
}

/// Read candidate `(id, project)` rows and classify them with the shared scoped
/// resolver. A candidate outside `project` is a miss, as Python's scoped queries
/// never see it.
async fn classify(
    tx: &Transaction<'_>,
    statement: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    project: Option<Uuid>,
) -> Result<SessionReference, TransactionError> {
    let candidates = tx
        .query(statement, params)
        .await?
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<Result<Vec<(Uuid, String)>, RowError>>()?;
    let project = project.map(|project| project.to_string());
    Ok(
        match resolve_scoped_ref(candidates, project.as_deref(), |(_, project)| project) {
            ScopedRefResolution::Found((id, _)) => SessionReference::Found(id),
            ScopedRefResolution::NotFound | ScopedRefResolution::OutsideProject => {
                SessionReference::NotFound
            }
            ScopedRefResolution::Ambiguous(rows) => {
                SessionReference::Ambiguous(rows.into_iter().map(|(id, _)| id).collect())
            }
        },
    )
}

fn read_id(row: &tokio_postgres::Row) -> Result<Uuid, TransactionError> {
    Ok(row.try_get(0).map_err(RowError::from)?)
}
