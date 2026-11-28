//! The caller sessions a `/mcp` meta-tool call names, resolved on the hub as Python's
//! `/mcp` wrapper resolves them before it seeds the call context.
//!
//! A reference is read in the forms Python reads: a session UUID (the session id, then the
//! external id across every project), a prefix of either, `#N` or `N` (a sequence number in
//! the caller's project), and `<project>#N` (a sequence number in the project named by
//! UUID or name). The context's project is the project the call names, by UUID or name,
//! or else the session's own project. A reference or a named project that does not
//! resolve, names more than one session, or cannot be read gives no context, so the call
//! relays and Python answers it.
//!
//! The caller's project is the one Python's project-context middleware seeds from the
//! current request: the project of the session the `x-gobby-session-id` header names, else
//! the `x-gobby-project-id` header's value. It scopes `#N` only when the reference, as
//! written, is digits after its leading `#`s; with no caller project, `#N` takes the
//! call's project. A caller project that does not resolve scopes nothing.
//!
//! Resolution is exact or it does not answer. A reference or project holding text outside
//! ASCII, a UUID-length text Python's `uuid.UUID` might read through `int`'s looser
//! syntax, and every hub error give no context, so Python answers those calls itself.
//! A hub or pool error is logged with a fixed message and its SQLSTATE only, because the
//! error's own text can quote the caller's reference or project.

use std::sync::Arc;

use axum::http::request::Parts;
use deadpool_postgres::tokio_postgres::types::ToSql;
use deadpool_postgres::tokio_postgres::{Client, Error, Row};
use gobby_core::postgres_pool::{Pool, PoolError};
use gobby_core::route_family::BoxFut;

use super::dispatch::CallContext;
use super::intercept::CallerSessions;

/// The request header naming the caller's own session.
const SESSION_HEADER: &str = "x-gobby-session-id";
/// The request header naming the caller's project.
const PROJECT_HEADER: &str = "x-gobby-project-id";

/// The caller-session resolver on the hub the daemon serves from.
pub struct HubCallerSessions {
    pool: Arc<Pool>,
}

impl HubCallerSessions {
    /// The resolver reading sessions and projects through `pool`, the daemon's serve pool.
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl CallerSessions for HubCallerSessions {
    fn resolve<'a>(
        &'a self,
        inbound: &'a Parts,
        reference: &'a str,
        project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async move {
            let client = match self.pool.get().await {
                Ok(client) => client,
                Err(error) => {
                    let state = match &error {
                        PoolError::Unavailable { source, .. } => source.code().map(|s| s.code()),
                        _ => None,
                    };
                    warn_unresolved(state);
                    return None;
                }
            };
            match context(&client, inbound, reference, project).await {
                Ok(context) => context,
                Err(Unread::Hub(error)) => {
                    warn_unresolved(error.code().map(|state| state.code()));
                    None
                }
                Err(Unread::Doubt) => None,
            }
        })
    }
}

/// The warning a hub or pool error leaves: a fixed message and the error's SQLSTATE
/// (`none` when it carries none), never the error's text.
fn warn_unresolved(sqlstate: Option<&str>) {
    let sqlstate = sqlstate.unwrap_or("none");
    tracing::warn!(
        sqlstate = %sqlstate,
        "caller session not resolved on the hub; the call relays"
    );
}

/// Why a lookup gives no answer of its own: a hub error, or text Python may read in a way
/// this port does not.
enum Unread {
    Hub(Error),
    Doubt,
}

impl From<Error> for Unread {
    fn from(error: Error) -> Self {
        Self::Hub(error)
    }
}

/// A resolved session: its id and its project's id.
struct Session {
    id: String,
    project_id: String,
}

/// The call context of `reference` with the call's `project`, as Python's
/// `_seed_call_context` and caller-session refusal leave it, or `None` where Python
/// refuses.
async fn context(
    client: &Client,
    inbound: &Parts,
    reference: &str,
    project: Option<&str>,
) -> Result<Option<CallContext>, Unread> {
    if !reference.is_ascii() || project.is_some_and(|project| !project.is_ascii()) {
        return Err(Unread::Doubt);
    }
    // An empty project names none; a named one that does not resolve is refused.
    let call_project = match project.filter(|project| !project.is_empty()) {
        Some(named) => match active_project(client, named).await? {
            Some(id) => Some(id),
            None => return Ok(None),
        },
        None => None,
    };
    // The caller-project scope is chosen on the reference as written.
    let caller_scope = if is_digits(reference.trim_start_matches('#')) {
        caller_project(client, inbound).await?
    } else {
        None
    };
    let scope = match caller_scope {
        Some(caller) => active_project(client, &caller).await?,
        None => call_project.clone(),
    };
    let reference = py_strip(reference);
    if reference.is_empty() || reference.eq_ignore_ascii_case("current") {
        return Ok(None);
    }
    let Some(session) = resolve_session(client, reference, scope.as_deref()).await? else {
        return Ok(None);
    };
    Ok(Some(CallContext {
        session_id: session.id,
        project_id: Some(call_project.unwrap_or(session.project_id)),
    }))
}

/// The caller's project as the request's headers name it: the project of the session the
/// session header names by UUID, else the project header's value (the project's own id
/// when that value is a project's UUID).
async fn caller_project(client: &Client, inbound: &Parts) -> Result<Option<String>, Unread> {
    if let Some(session) = header(inbound, SESSION_HEADER)?
        && python_uuid(session)?.is_some()
    {
        let row = client
            .query_opt(
                "SELECT project_id::text FROM sessions WHERE id = $1::text::uuid",
                &[&session],
            )
            .await?;
        if let Some(row) = row {
            return Ok(Some(row.try_get(0)?));
        }
    }
    let Some(project) = header(inbound, PROJECT_HEADER)? else {
        return Ok(None);
    };
    if python_uuid(project)?.is_some() {
        let row = client
            .query_opt(
                "SELECT id::text FROM projects WHERE id = $1::text::uuid",
                &[&project],
            )
            .await?;
        if let Some(row) = row {
            return Ok(Some(row.try_get(0)?));
        }
    }
    Ok(Some(project.to_owned()))
}

/// The first non-empty value of header `name`. A value outside visible ASCII is read by
/// Python as latin-1, which this port does not follow.
fn header<'a>(inbound: &'a Parts, name: &str) -> Result<Option<&'a str>, Unread> {
    match inbound.headers.get(name) {
        None => Ok(None),
        Some(value) => match value.to_str() {
            Ok("") => Ok(None),
            Ok(text) => Ok(Some(text)),
            Err(_) => Err(Unread::Doubt),
        },
    }
}

/// The session `reference` (stripped, not empty) names, as Python's
/// `resolve_session_reference` resolves it, with `scope` the project of a `#N` or `N`
/// lookup. A UUID or prefix is looked up across every project, as Python resolves it with
/// no project. None or more than one match is no session.
async fn resolve_session(
    client: &Client,
    reference: &str,
    scope: Option<&str>,
) -> Result<Option<Session>, Unread> {
    if let Some((project_ref, seq)) = qualified(reference) {
        let Some(project) = active_project(client, project_ref).await? else {
            return Ok(None);
        };
        return by_seq_num(client, &project, seq).await;
    }
    let (hashed, digits) = match reference.strip_prefix('#') {
        Some(rest) => (true, rest),
        None => (false, reference),
    };
    if is_digits(digits) {
        if !hashed && digits.len() >= 8 {
            let rows = client
                .query(
                    "SELECT id::text, project_id::text FROM sessions \
                     WHERE id::text LIKE $1 ESCAPE '\\' LIMIT 2",
                    &[&like_prefix(digits)],
                )
                .await?;
            if let [row] = rows.as_slice() {
                return Ok(Some(session_of(row)?));
            }
        }
        let Some(scope) = scope else {
            return Ok(None);
        };
        return by_seq_num(client, scope, digits).await;
    }
    if let Some(canonical) = python_uuid(reference)? {
        let row = client
            .query_opt(
                "SELECT id::text, project_id::text FROM sessions WHERE id = $1::text::uuid",
                &[&canonical],
            )
            .await?;
        if let Some(row) = row {
            return Ok(Some(session_of(&row)?));
        }
        let rows = client
            .query(
                "SELECT id::text, project_id::text FROM sessions \
                 WHERE external_id = $1 LIMIT 5",
                &[&canonical],
            )
            .await?;
        return single(&rows);
    }
    let prefix = like_prefix(reference);
    let rows = client
        .query(
            "SELECT id::text, project_id::text FROM sessions \
             WHERE id::text LIKE $1 ESCAPE '\\' LIMIT 5",
            &[&prefix],
        )
        .await?;
    if !rows.is_empty() {
        return single(&rows);
    }
    let rows = client
        .query(
            "SELECT id::text, project_id::text FROM sessions \
             WHERE external_id LIKE $1 ESCAPE '\\' LIMIT 5",
            &[&prefix],
        )
        .await?;
    single(&rows)
}

/// The session numbered `seq` (ASCII digits) in project `project_id`. A number past the
/// column's range names no row.
async fn by_seq_num(
    client: &Client,
    project_id: &str,
    seq: &str,
) -> Result<Option<Session>, Unread> {
    let Some(seq_num) = seq.parse::<i32>().ok() else {
        return Ok(None);
    };
    let row = client
        .query_opt(
            "SELECT id::text, project_id::text FROM sessions \
             WHERE project_id = $1::text::uuid AND seq_num = $2",
            &[&project_id as &(dyn ToSql + Sync), &seq_num],
        )
        .await?;
    Ok(row.map(|row| session_of(&row)).transpose()?)
}

/// An active project's id by UUID, then by name, as Python's `resolve_ref` and
/// `_resolve_project_id` find it. The UUID lookup passes the reference as written, so a
/// spelling the hub's uuid input refuses is a hub error, as it is in Python.
async fn active_project(client: &Client, project_ref: &str) -> Result<Option<String>, Unread> {
    if python_uuid(project_ref)?.is_some() {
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
    Ok(row.map(|row| row.try_get(0)).transpose()?)
}

/// The one session in `rows`, or `None` for none or more than one.
fn single(rows: &[Row]) -> Result<Option<Session>, Unread> {
    match rows {
        [row] => Ok(Some(session_of(row)?)),
        _ => Ok(None),
    }
}

/// The session a row of `id, project_id` holds.
fn session_of(row: &Row) -> Result<Session, Error> {
    Ok(Session {
        id: row.try_get(0)?,
        project_id: row.try_get(1)?,
    })
}

/// The project and sequence number of a `<project>#N` reference: Python's
/// `^(?P<project>[^#\s].*)#(?P<seq>[0-9]+)$` in full. Digits hold no `#`, so the split is
/// at the last one, and `.` takes no newline.
fn qualified(reference: &str) -> Option<(&str, &str)> {
    let (project, seq) = reference.rsplit_once('#')?;
    let first = project.chars().next()?;
    (is_digits(seq) && first != '#' && !is_py_space(first) && !project.contains('\n'))
        .then_some((project, seq))
}

/// Python's `str.isdigit` on ASCII text.
fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Python's whitespace on ASCII text, which `str.strip` and the `\s` class take.
fn is_py_space(c: char) -> bool {
    matches!(c, '\t'..='\r' | '\x1c'..='\x1f' | ' ')
}

/// Python's `str.strip()` on ASCII text.
fn py_strip(text: &str) -> &str {
    text.trim_matches(is_py_space)
}

/// A `LIKE` pattern matching values that start with `prefix`, its wildcards escaped.
fn like_prefix(prefix: &str) -> String {
    let escaped = prefix
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("{escaped}%")
}

/// The canonical spelling of ASCII `text` when Python's `uuid.UUID(text)` reads it as 32
/// hex digits once `urn:` and `uuid:` are removed, braces are stripped from both ends and
/// hyphens are removed; `None` when that leaves anything but 32 characters, which Python
/// refuses. Any other 32 characters are a doubt, because `int(hex, 16)` also reads signs,
/// whitespace, a `0x` prefix and underscores.
fn python_uuid(text: &str) -> Result<Option<String>, Unread> {
    let hex = text.replace("urn:", "").replace("uuid:", "");
    let hex = hex.trim_matches(['{', '}']).replace('-', "");
    if hex.len() != 32 {
        return Ok(None);
    }
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Unread::Doubt);
    }
    let h = hex.to_ascii_lowercase();
    Ok(Some(format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_uuid_reads_hex_spellings_and_doubts_int_syntax() {
        let canonical = "4a000000-0000-4000-8000-0000000000bb";
        for spelling in [
            "4a000000-0000-4000-8000-0000000000bb",
            "4A000000-0000-4000-8000-0000000000BB",
            "{4a000000-0000-4000-8000-0000000000bb}",
            "urn:uuid:4a000000-0000-4000-8000-0000000000bb",
            "4a00000000004000800000000000-00bb",
        ] {
            assert!(
                matches!(python_uuid(spelling), Ok(Some(ref found)) if found == canonical),
                "{spelling}"
            );
        }
        for not_a_uuid in ["", "4d1a", "4a000000-0000-4000-8000-0000000000b"] {
            assert!(matches!(python_uuid(not_a_uuid), Ok(None)), "{not_a_uuid}");
        }
        for doubt in [
            "+00000000000000000000000000000ff",
            "0x000000000000000000000000000_ff",
            "4a000000-0000-4000-8000-0000000000bg",
        ] {
            assert!(matches!(python_uuid(doubt), Err(Unread::Doubt)), "{doubt}");
        }
    }

    #[test]
    fn a_qualified_reference_splits_at_its_last_hash() {
        assert_eq!(qualified("synthetic#42"), Some(("synthetic", "42")));
        assert_eq!(qualified("a#b#7"), Some(("a#b", "7")));
        for refused in [
            "#42",
            "##42",
            " x#42",
            "\x1cx#42",
            "a\nb#42",
            "synthetic#",
            "synthetic#4a",
            "synthetic",
        ] {
            assert_eq!(qualified(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn strip_and_like_prefix_follow_python() {
        assert_eq!(py_strip("\x1f\t #3 \x0b"), "#3");
        assert_eq!(like_prefix(r"a_b%c\d"), r"a\_b\%c\\d%");
    }
}
