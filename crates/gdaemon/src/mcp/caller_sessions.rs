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
//! The reference itself is resolved by the front door's shared session reference resolver,
//! with a project scope only for a `#N` or `N` reference, as Python passes one
//! (`_ref_requires_project_scope` and its use in `src/gobby/utils/session_context.py`,
//! 274-284 and 365-371): a UUID or prefix, external ids included, is looked up across
//! every project. The session's project is then read from its hub row.
//!
//! Resolution is exact or it does not answer. A reference or project holding text outside
//! ASCII, a UUID-length text Python's `uuid.UUID` might read through `int`'s looser
//! syntax, a `<project>#N` whose project part holds a newline, and every hub error give no
//! context, so Python answers those calls itself. A hub or pool error is logged with a
//! fixed message and its SQLSTATE only, because the error's own text can quote the
//! caller's reference or project.

use std::sync::Arc;

use axum::http::request::Parts;
use deadpool_postgres::tokio_postgres::{Client, Error};
use gobby_core::postgres_pool::{Pool, PoolError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_ref;

use super::authority::EffectAuthority;
use crate::front_door::admission::cookie::{is_py_space, py_strip};

use super::dispatch::CallContext;
use super::intercept::CallerSessions;

mod agent;
mod operator;
pub(super) use agent::{AgentResolutionError, resolve_rest_agent};
pub(super) use operator::OperatorResolutionError;
pub(super) use operator::validate_rest_terminal_header;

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
    fn operator_store(&self) -> Option<&HubCallerSessions> {
        Some(self)
    }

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
            let resolved = context(&client, inbound, reference, project).await;
            drop(client);
            match resolved {
                // The call's authority comes from the credential the front door verified;
                // a request with no outbound form carries none, and the policy refuses it.
                Ok(Some(context)) => Some(
                    match EffectAuthority::from_verified(inbound, &self.pool).await {
                        Ok(authority) => context.with_authority(authority),
                        Err(_) => context,
                    },
                ),
                Ok(None) => None,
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
    // `py_strip` reads Unicode whitespace; the ASCII check above keeps it Python's strip.
    let reference = py_strip(reference);
    if reference.is_empty() || reference.eq_ignore_ascii_case("current") {
        return Ok(None);
    }
    relay_on_doubt(reference)?;
    // The scope reaches the resolver only for a digit reference, read stripped with one
    // leading `#` removed, so no UUID or prefix lookup is held to a project
    // (`src/gobby/utils/session_context.py:274-284, 365-371`).
    let scope = scope.filter(|_| is_digits(reference.strip_prefix('#').unwrap_or(reference)));
    let Some(session_id) = session_ref::resolve(client, reference, scope.as_deref()).await? else {
        return Ok(None);
    };
    let Some(session_project) = session_project(client, &session_id).await? else {
        return Ok(None);
    };
    Ok(Some(CallContext::new(
        session_id,
        Some(call_project.unwrap_or(session_project)),
    )))
}

/// Refuses, as a doubt, text the shared resolver reads where this port does not follow
/// Python's reading exactly: a `<project>#N` whose project part holds a newline, which
/// Python's `^(?P<project>[^#\s].*)#(?P<seq>[0-9]+)$` does not match (its `.` takes no
/// newline), and a UUID-length reference, or `<project>#N` project part, that only
/// `int`'s looser syntax reads as hex.
fn relay_on_doubt(reference: &str) -> Result<(), Unread> {
    if let Some((project, seq)) = reference.rsplit_once('#')
        && is_digits(seq)
        && project
            .chars()
            .next()
            .is_some_and(|first| first != '#' && !is_py_space(first))
    {
        if project.contains('\n') {
            return Err(Unread::Doubt);
        }
        return python_uuid(project).map(drop);
    }
    if is_digits(reference.strip_prefix('#').unwrap_or(reference)) {
        return Ok(());
    }
    python_uuid(reference).map(drop)
}

/// The project of the session `session_id`, read from its hub row as Python reads it
/// (`session_manager.get` in `src/gobby/utils/session_context.py:389-392`).
async fn session_project(client: &Client, session_id: &str) -> Result<Option<String>, Error> {
    let row = client
        .query_opt(
            "SELECT project_id::text FROM sessions WHERE id = $1::text::uuid",
            &[&session_id],
        )
        .await?;
    Ok(row.map(|row| row.try_get(0)).transpose()?.flatten())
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

/// An active project's id by UUID, then by name, as Python's `resolve_ref` finds the call's
/// and the caller's project. The UUID lookup passes the reference as written, so a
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

/// Python's `str.isdigit` on ASCII text, which both scope rules read: the caller-project
/// choice (`src/gobby/mcp_proxy/server.py:423-425`) and the resolver's scope.
fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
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
    fn text_the_shared_resolver_reads_past_python_is_a_doubt() {
        for doubt in [
            "synthetic\nlined#3",
            "+4d1a000000040008000000000000001#3",
            "+4d1a000000040008000000000000001",
            "4d1a_000000040008000000000000001",
        ] {
            assert!(
                matches!(relay_on_doubt(doubt), Err(Unread::Doubt)),
                "{doubt:?}"
            );
        }
        for read in [
            "synthetic-away#3",
            "4d000000-0000-4000-8000-0000000000b0#3",
            "#3",
            "12345678",
            "##3",
            " x#3",
            "4d1a0000-0000-4000-8000-000000000001",
            "4d1a",
            "synthetic\nlined",
        ] {
            assert!(relay_on_doubt(read).is_ok(), "{read:?}");
        }
    }
}
