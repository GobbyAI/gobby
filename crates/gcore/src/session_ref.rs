//! Session references resolved the way Python's `resolve_session_reference`
//! (`storage/session_resolution.py`) resolves them, for an agent token's session header.
//!
//! The forms are `<project>#N` (a project by UUID, then by name, then its sequence
//! number), `#N` and `N` (a sequence number in the caller's project; a plain number of eight
//! or more digits that prefixes exactly one session id names that session instead), a
//! UUID (the session id, then the external id), and a prefix (of the session id across
//! projects, then of the external id). With a project, the sequence-number and external-id
//! lookups stay in it, as an agent token's session header resolves. With none, `#N` and `N`
//! name nothing and the external id is looked up across projects, as `/mcp` resolves
//! (`resolve_and_seed_contexts` in `utils/session_context.py`). A reference that names no
//! session or more than one resolves to nothing, as Python's `ValueError` does at the auth
//! boundary.

use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Error, Row};

use crate::admission::{is_py_space, py_strip};

/// Why a reference names no single session. Each refusal displays the text of the
/// `ValueError` Python's `resolve_session_reference` raises for it, verbatim; a failing query
/// displays the hub's error.
#[derive(Debug, thiserror::Error)]
pub enum SessionRefError {
    #[error("Empty session reference")]
    Empty,
    /// A `<project>#N` reference whose project part names no active project.
    #[error("Cannot resolve session '{reference}': project '{project}' not found")]
    ProjectNotFound { reference: String, project: String },
    /// A `<project>#N` reference whose project has no session `seq` (`int()`'s decimal text).
    #[error("Session #{seq} not found in project '{project}'")]
    NotInNamedProject { seq: String, project: String },
    /// A `#N` or `N` reference with no project to look it up in.
    #[error(
        "Cannot resolve session #{seq}: project context is required for #N lookups. Pass a \
         full UUID or ensure project context is set."
    )]
    ProjectRequired { seq: String },
    /// A `#N` or `N` reference whose project has no session `seq`.
    #[error(
        "Session #{seq} not found in project. #N refs are project-scoped; address a session in \
         another project as '<project>#N' (project name or UUID) or by its full session UUID."
    )]
    NotInProject { seq: String },
    /// Digits `str.isdigit` accepts and `int()` refuses. Python's message quotes at most 200
    /// characters of the literal's repr (`%.200R`).
    #[error("invalid literal for int() with base 10: {}", py_repr_200(literal))]
    InvalidLiteral { literal: String },
    /// More decimal digits than Python's default integer string conversion limit.
    #[error(
        "Exceeds the limit ({PY_INT_MAX_STR_DIGITS} digits) for integer string conversion: \
         value has {digits} digits; use sys.set_int_max_str_digits() to increase the limit"
    )]
    TooManyDigits { digits: usize },
    #[error("Session '{reference}' not found")]
    NotFound { reference: String },
    /// A UUID that names no session id and more than one external id. `ids` holds every row
    /// the lookup returned (at most five).
    #[error(
        "Ambiguous session reference '{reference}' \u{2014} external_id matches {} sessions in \
         {} (ids: {}). Pass the primary-key UUID to disambiguate.",
        ids.len(),
        scope(project.as_deref()),
        shown(ids)
    )]
    AmbiguousExternalId {
        reference: String,
        project: Option<String>,
        ids: Vec<String>,
    },
    /// A prefix of more than one session id.
    #[error(
        "Ambiguous session '{reference}' matches: {}...",
        ids.iter().take(3).map(String::as_str).collect::<Vec<_>>().join(", ")
    )]
    AmbiguousPrefix { reference: String, ids: Vec<String> },
    /// A prefix of no session id and of more than one external id.
    #[error(
        "Ambiguous session prefix '{reference}' \u{2014} external_id prefix matches {} sessions \
         in {} (ids: {}). Pass the primary-key UUID to disambiguate.",
        ids.len(),
        scope(project.as_deref()),
        shown(ids)
    )]
    AmbiguousExternalPrefix {
        reference: String,
        project: Option<String>,
        ids: Vec<String>,
    },
    #[error(transparent)]
    Query(#[from] Error),
}

/// CPython's default `sys.get_int_max_str_digits()`, which `int()` enforces on a decimal
/// string (`Include/internal/pycore_long.h`, `_PY_LONG_DEFAULT_MAX_STR_DIGITS`).
const PY_INT_MAX_STR_DIGITS: usize = 4300;

/// Python's `%.200R` of a string of digits: its single-quoted repr cut to 200 characters.
/// Digits need no escape and hold no quote (`session_ref/gen_digits.py` checks every one).
fn py_repr_200(literal: &str) -> String {
    format!("'{literal}'").chars().take(200).collect()
}

/// Where an external-id lookup ran, as Python names it.
fn scope(project: Option<&str>) -> String {
    project.map_or_else(
        || "database".to_owned(),
        |project| format!("project {project}"),
    )
}

/// The first three ids, then `...` when more matched.
fn shown(ids: &[String]) -> String {
    let first: Vec<&str> = ids.iter().take(3).map(String::as_str).collect();
    let more = if ids.len() > 3 { "..." } else { "" };
    format!("{}{more}", first.join(", "))
}

/// The session id `reference` names, with `project` scoping the sequence-number and
/// external-id lookups, or why it names none or more than one.
pub async fn resolve_reference(
    client: &Client,
    reference: &str,
    project: Option<&str>,
) -> Result<String, SessionRefError> {
    resolve(client, reference, project)
        .await?
        .ok_or_else(|| SessionRefError::NotFound {
            reference: reference.to_owned(),
        })
}

/// The session id `reference` names, with `project` scoping the sequence-number and
/// external-id lookups, or `None` when it names none or more than one. A failing query is
/// an error, which the caller reads as unresolved.
pub async fn resolve(
    client: &Client,
    reference: &str,
    project: Option<&str>,
) -> Result<Option<String>, Error> {
    if reference.is_empty() {
        return Ok(None);
    }
    if let Some((project_ref, seq)) = qualified(reference) {
        let Some(project) = resolve_project(client, project_ref).await? else {
            return Ok(None);
        };
        return by_seq_num(client, &project, seq).await;
    }
    let (hashed, seq) = match reference.strip_prefix('#') {
        Some(rest) => (true, rest),
        None => (false, reference),
    };
    if py_isdigit(seq) {
        if !hashed && seq.chars().count() >= 8 {
            let rows = client
                .query(
                    "SELECT id::text FROM sessions WHERE id::text LIKE $1 ESCAPE '\\' LIMIT 2",
                    &[&like_prefix(seq)],
                )
                .await?;
            if let [row] = rows.as_slice() {
                return Ok(Some(row.try_get(0)?));
            }
        }
        let Some(project_id) = project.filter(|project_id| !project_id.is_empty()) else {
            return Ok(None);
        };
        return by_seq_num(client, project_id, seq).await;
    }
    if let Some(canonical) = python_uuid(reference) {
        let row = client
            .query_opt(
                "SELECT id::text FROM sessions WHERE id = $1::text::uuid",
                &[&canonical],
            )
            .await?;
        if let Some(row) = row {
            return Ok(Some(row.try_get(0)?));
        }
        let rows = by_external_id(client, "external_id = $1", &canonical, project).await?;
        return single(&rows);
    }
    let prefix = like_prefix(reference);
    let rows = client
        .query(
            "SELECT id::text FROM sessions WHERE id::text LIKE $1 ESCAPE '\\' LIMIT 5",
            &[&prefix],
        )
        .await?;
    if !rows.is_empty() {
        return single(&rows);
    }
    let rows = by_external_id(client, "external_id LIKE $1 ESCAPE '\\'", &prefix, project).await?;
    single(&rows)
}

/// Up to five sessions whose external id meets `condition` on `$1`, in `project` when one
/// is given and across projects when none is.
async fn by_external_id(
    client: &Client,
    condition: &str,
    value: &str,
    project: Option<&str>,
) -> Result<Vec<Row>, Error> {
    match project {
        Some(project_id) => {
            let sql = format!(
                "SELECT id::text FROM sessions \
                 WHERE {condition} AND project_id = $2::text::uuid LIMIT 5"
            );
            client.query(&sql, &[&value, &project_id]).await
        }
        None => {
            let sql = format!("SELECT id::text FROM sessions WHERE {condition} LIMIT 5");
            client.query(&sql, &[&value]).await
        }
    }
}

/// The one id in `rows`, or `None` for none or more than one.
fn single(rows: &[Row]) -> Result<Option<String>, Error> {
    match rows {
        [row] => Ok(Some(row.try_get(0)?)),
        _ => Ok(None),
    }
}

/// The session numbered `seq` (ASCII digits, or Python digits that `int` refuses) in
/// `project_id`.
async fn by_seq_num(client: &Client, project_id: &str, seq: &str) -> Result<Option<String>, Error> {
    // `int()` refuses the superscript digits `isdigit` accepts. A number past the integer
    // column's range names no row.
    let Some(seq_num) = seq
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| seq.parse::<i64>().ok())
        .flatten()
        .and_then(|value| i32::try_from(value).ok())
    else {
        return Ok(None);
    };
    let row = client
        .query_opt(
            "SELECT id::text FROM sessions WHERE project_id = $1::text::uuid AND seq_num = $2",
            &[&project_id as &(dyn ToSql + Sync), &seq_num],
        )
        .await?;
    row.map(|row| row.try_get(0)).transpose()
}

/// An active project's id by UUID, then by name, as Python's `_resolve_project_id`. The
/// UUID lookup passes the reference as written, so a spelling Python's `uuid.UUID` takes
/// and the hub's uuid input refuses is a failing query.
async fn resolve_project(client: &Client, project_ref: &str) -> Result<Option<String>, Error> {
    if python_uuid(project_ref).is_some() {
        let row = client
            .query_opt(
                "SELECT id::text FROM projects \
                 WHERE id = $1::text::uuid AND deleted_at IS NULL",
                &[&project_ref],
            )
            .await?;
        if let Some(row) = row {
            return Ok(Some(row.try_get(0)?));
        }
    }
    let row = client
        .query_opt(
            "SELECT id::text FROM projects WHERE name = $1 AND deleted_at IS NULL",
            &[&project_ref],
        )
        .await?;
    row.map(|row| row.try_get(0)).transpose()
}

/// The project and sequence number of a `<project>#N` reference: Python's
/// `^(?P<project>[^#\s].*)#(?P<seq>[0-9]+)$`. Digits hold no `#`, so the split is at the
/// last one. The pattern's `.` takes no newline, so a project part holding one is no match.
fn qualified(reference: &str) -> Option<(&str, &str)> {
    let (project, seq) = reference.rsplit_once('#')?;
    let first = project.chars().next()?;
    let seq_ok = !seq.is_empty() && seq.bytes().all(|byte| byte.is_ascii_digit());
    let project_ok = first != '#' && !is_py_space(first) && !project.contains('\n');
    (seq_ok && project_ok).then_some((project, seq))
}

/// Python's `str.isdigit` over the latin-1 range a decoded header can hold: ASCII digits
/// and the superscripts one, two and three.
fn py_isdigit(text: &str) -> bool {
    !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '\u{b2}' | '\u{b3}' | '\u{b9}'))
}

/// A `LIKE` pattern matching values that start with `prefix`, its wildcards escaped.
fn like_prefix(prefix: &str) -> String {
    let escaped = prefix
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("{escaped}%")
}

/// The canonical spelling of `text` when Python's `uuid.UUID(text)` accepts it: `urn:` and
/// `uuid:` removed, braces stripped from both ends, hyphens removed, then 32 characters
/// that `int(hex, 16)` reads as a value in 128 bits.
fn python_uuid(text: &str) -> Option<String> {
    let hex = text.replace("urn:", "").replace("uuid:", "");
    let hex = hex.trim_matches(['{', '}']).replace('-', "");
    if hex.chars().count() != 32 {
        return None;
    }
    let value = python_int_base16(&hex)?;
    let h = format!("{value:032x}");
    Some(format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    ))
}

/// Python's `int(text, 16)` on hyphen-free text: surrounding whitespace, an optional `+`,
/// an optional `0x` prefix, and hex digits with single underscores between them (one may
/// follow the prefix).
fn python_int_base16(text: &str) -> Option<u128> {
    let text = py_strip(text);
    let rest = text.strip_prefix('+').unwrap_or(text);
    let (prefixed, digits) = match rest.get(..2) {
        Some("0x" | "0X") => (true, &rest[2..]),
        _ => (false, rest),
    };
    let digits = match digits.strip_prefix('_') {
        Some(after) if prefixed => after,
        _ => digits,
    };
    let mut value: u128 = 0;
    let mut previous_digit = false;
    for c in digits.chars() {
        if c == '_' {
            if !previous_digit {
                return None;
            }
            previous_digit = false;
            continue;
        }
        let digit = c.to_digit(16)?;
        value = value.checked_mul(16)?.checked_add(u128::from(digit))?;
        previous_digit = true;
    }
    previous_digit.then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_uuid_reads_the_spellings_python_reads() {
        let canonical = Some("4a000000-0000-4000-8000-0000000000bb".to_owned());
        for spelling in [
            "4a000000-0000-4000-8000-0000000000bb",
            "4A000000-0000-4000-8000-0000000000BB",
            "{4a000000-0000-4000-8000-0000000000bb}",
            "urn:uuid:4a000000-0000-4000-8000-0000000000bb",
        ] {
            assert_eq!(python_uuid(spelling), canonical, "{spelling}");
        }
        // `int` reads a leading `+`, surrounding whitespace, a `0x` prefix and single
        // underscores between digits.
        let small = Some("00000000-0000-0000-0000-0000000000ff".to_owned());
        for spelling in [
            "0000000000000000000000000000_0ff",
            "+00000000000000000000000000000ff",
            " 00000000000000000000000000000ff",
            "0x000000000000000000000000000_ff",
        ] {
            assert_eq!(python_uuid(spelling), small, "{spelling:?}");
        }
        for refused in [
            "",
            "4a000000-0000-4000-8000-0000000000b",
            "4a000000-0000-4000-8000-0000000000bg",
            "00000000000000000000000000__00ff",
            "4a000000000040008000000000000bb_",
        ] {
            assert_eq!(python_uuid(refused), None, "{refused}");
        }
    }

    #[test]
    fn a_qualified_reference_splits_at_its_last_hash() {
        assert_eq!(qualified("gobby#42"), Some(("gobby", "42")));
        assert_eq!(qualified("a#b#7"), Some(("a#b", "7")));
        // Python's `.` takes no newline, so a project part holding one is no match.
        for refused in [
            "#42",
            "##42",
            " x#42",
            "gobby#",
            "gobby#4a",
            "gobby",
            "gob\nby#42",
            "gobby\n#42",
        ] {
            assert_eq!(qualified(refused), None, "{refused}");
        }
    }

    #[test]
    fn like_prefix_escapes_wildcards() {
        assert_eq!(like_prefix(r"a_b%c\d"), r"a\_b\%c\\d%");
    }
}
