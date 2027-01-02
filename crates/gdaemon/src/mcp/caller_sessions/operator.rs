//! Native lookup of the caller identity selected by a verified operator.

use axum::http::{HeaderMap, request::Parts};
use deadpool_postgres::tokio_postgres::{Client, Error};
use gobby_core::session_ref;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{HubCallerSessions, PROJECT_HEADER, SESSION_HEADER, Unread, active_project, py_strip};
use crate::front_door::admission::agent::AGENT_RUN_HEADER;
use crate::mcp::authority::AuthorityClass;

const CALLER_PROJECT_HEADER: &str = "x-gobby-caller-project-id";
const TERMINAL_HEADER: &str = "x-gobby-terminal-context";
const TERMINAL_FIELDS: [&str; 6] = [
    "parent_pid",
    "tty",
    "term_program",
    "term_session_id",
    "gobby_terminal_id",
    "gobby_pane_ref",
];

#[derive(Debug)]
pub(in crate::mcp) enum OperatorResolutionError {
    SessionRequired,
    SelectorForbidden,
    ProjectNotFound(String),
    /// Python's exact detail for a missing or wrong run of the named session. REST only.
    RunIdentity(&'static str),
    StoreUnavailable,
}

impl From<Error> for OperatorResolutionError {
    fn from(_: Error) -> Self {
        Self::StoreUnavailable
    }
}

impl From<Unread> for OperatorResolutionError {
    fn from(error: Unread) -> Self {
        match error {
            Unread::Hub(_) => Self::StoreUnavailable,
            Unread::Doubt => Self::SessionRequired,
        }
    }
}

#[derive(Default)]
pub(in crate::mcp) struct OperatorScope {
    pub session: Option<String>,
    pub project: Option<String>,
    pub dispatch_project: Option<String>,
}

enum Selector<'a> {
    Unbound,
    Session(&'a str),
    Terminal(Map<String, Value>),
}

enum CallerProject<'a> {
    Rest(Option<&'a str>),
    Mcp(&'a Parts),
}

impl HubCallerSessions {
    pub(in crate::mcp) async fn resolve_rest_operator(
        &self,
        class: AuthorityClass,
        headers: &HeaderMap,
        wrapper: bool,
        needs_run: bool,
    ) -> Result<(OperatorScope, Option<Map<String, Value>>), OperatorResolutionError> {
        use OperatorResolutionError::{SelectorForbidden, SessionRequired};

        let terminal_seen = headers.contains_key(TERMINAL_HEADER);
        if class != AuthorityClass::Browser
            && (headers.contains_key(SESSION_HEADER) || terminal_seen)
        {
            return Err(SelectorForbidden);
        }
        let session = header(headers, SESSION_HEADER)?;
        if terminal_seen && !wrapper && session.is_none() {
            return Err(SessionRequired);
        }
        let terminal = if terminal_seen && wrapper {
            Some(terminal_header(headers)?)
        } else {
            None
        };
        let (selector, backfill) = match (session, terminal) {
            (Some(reference), terminal) => (Selector::Session(reference), terminal),
            (None, Some(context)) => (Selector::Terminal(context), None),
            (None, None) if wrapper => return Err(SessionRequired),
            (None, None) => (Selector::Unbound, None),
        };
        let scope = self
            .resolve_operator(
                selector,
                CallerProject::Rest(header(headers, CALLER_PROJECT_HEADER)?),
                header(headers, PROJECT_HEADER)?,
            )
            .await?;
        if needs_run && let Some(session) = &scope.session {
            self.check_agent_run(headers, session).await?;
        }
        Ok((scope, backfill))
    }

    /// An agent's session needs its run's identity, whoever names it (request_context.py:342-377).
    async fn check_agent_run(
        &self,
        headers: &HeaderMap,
        session: &str,
    ) -> Result<(), OperatorResolutionError> {
        use OperatorResolutionError::{RunIdentity, StoreUnavailable};

        const INVALID: OperatorResolutionError = RunIdentity("Invalid agent run identity");
        let mut named = headers.get_all(AGENT_RUN_HEADER).iter();
        let run = match (named.next(), named.next()) {
            (None, _) => None,
            (Some(value), None) if value.is_empty() => None,
            (Some(value), None) => Some(
                value
                    .to_str()
                    .ok()
                    .and_then(|text| Uuid::parse_str(text).ok())
                    .ok_or(INVALID)?,
            ),
            (Some(_), Some(_)) => return Err(INVALID),
        };
        let client = self.pool.get().await.map_err(|_| StoreUnavailable)?;
        let found: bool = match run {
            Some(run) => client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM agent_runs
                     WHERE id = $1 AND child_session_id = $2::text::uuid
                       AND status IN ('pending', 'running'))",
                    &[&run, &session],
                )
                .await?
                .try_get(0)?,
            None => client
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM agent_runs
                     WHERE child_session_id = $1::text::uuid
                       AND status IN ('queued', 'pending', 'running'))",
                    &[&session],
                )
                .await?
                .try_get(0)?,
        };
        match (run, found) {
            (Some(_), false) => Err(INVALID),
            (None, true) => Err(RunIdentity("Missing agent run identity")),
            _ => Ok(()),
        }
    }

    pub(in crate::mcp) async fn resolve_mcp_operator(
        &self,
        inbound: &Parts,
        session: Option<&str>,
        project: Option<&str>,
    ) -> Result<OperatorScope, OperatorResolutionError> {
        let selector = session.map_or(Selector::Unbound, Selector::Session);
        self.resolve_operator(selector, CallerProject::Mcp(inbound), project)
            .await
    }

    async fn resolve_operator(
        &self,
        selector: Selector<'_>,
        caller_project: CallerProject<'_>,
        target_project: Option<&str>,
    ) -> Result<OperatorScope, OperatorResolutionError> {
        use OperatorResolutionError::{SessionRequired, StoreUnavailable};

        if matches!(selector, Selector::Unbound)
            && !matches!(caller_project, CallerProject::Rest(Some(_)))
            && target_project.is_none()
        {
            return Ok(OperatorScope::default());
        }
        let client = self.pool.get().await.map_err(|_| StoreUnavailable)?;
        let target = project(&client, target_project).await?;
        let rest = matches!(caller_project, CallerProject::Rest(_));
        let caller = match caller_project {
            CallerProject::Rest(reference) => project(&client, reference).await?,
            // The wrapper session alone selects identity; ambient context scopes a local number.
            CallerProject::Mcp(inbound)
                if matches!(&selector, Selector::Session(reference)
                    if super::is_digits(reference.trim_start_matches('#'))) =>
            {
                match super::caller_project(&client, inbound).await? {
                    Some(reference) => Some(
                        active_project(&client, &reference)
                            .await?
                            .ok_or(SessionRequired)?,
                    ),
                    None => None,
                }
            }
            CallerProject::Mcp(_) => None,
        };
        let hint = caller.as_deref().or(target.as_deref());
        let session = match selector {
            Selector::Unbound => {
                return Ok(OperatorScope {
                    session: None,
                    project: caller,
                    dispatch_project: target,
                });
            }
            Selector::Session(reference) => {
                let reference = py_strip(reference);
                if reference.is_empty() || reference.eq_ignore_ascii_case("current") {
                    return Err(SessionRequired);
                }
                let inferred = if rest && hint.is_none() {
                    unique_seq_project(&client, reference).await?
                } else {
                    None
                };
                session_ref::resolve(&client, reference, hint.or(inferred.as_deref())).await?
            }
            Selector::Terminal(context) => {
                let scope = hint
                    .and_then(|id| Uuid::parse_str(id).ok())
                    .ok_or(SessionRequired)?;
                gobby_sessions::lookup::find_live_terminal_caller(&client, scope, &context)
                    .await?
                    .map(|id| id.to_string())
            }
        }
        .ok_or(SessionRequired)?;
        let project = super::session_project(&client, &session)
            .await?
            .ok_or(SessionRequired)?;
        if rest && caller.as_ref().is_some_and(|caller| caller != &project) {
            return Err(SessionRequired);
        }
        let dispatch_project = if !rest || caller.is_some() {
            target.unwrap_or_else(|| project.clone())
        } else {
            project.clone()
        };
        Ok(OperatorScope {
            session: Some(session),
            project: Some(project),
            dispatch_project: Some(dispatch_project),
        })
    }
}

fn header<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> Result<Option<&'a str>, OperatorResolutionError> {
    let Some(value) = headers.get(name) else {
        return Ok(None);
    };
    let value = value
        .to_str()
        .map_err(|_| OperatorResolutionError::SessionRequired)?;
    if headers.get_all(name).iter().count() != 1 || py_strip(value).is_empty() {
        return Err(OperatorResolutionError::SessionRequired);
    }
    Ok(Some(value))
}

pub(in crate::mcp) fn validate_rest_terminal_header(
    headers: &HeaderMap,
    wrapper: bool,
) -> Result<(), OperatorResolutionError> {
    if wrapper && headers.contains_key(TERMINAL_HEADER) {
        terminal_header(headers)?;
    }
    Ok(())
}

fn terminal_header(headers: &HeaderMap) -> Result<Map<String, Value>, OperatorResolutionError> {
    use OperatorResolutionError::SessionRequired;

    let text = header(headers, TERMINAL_HEADER)?.ok_or(SessionRequired)?;
    let context: Map<String, Value> = serde_json::from_str(text).map_err(|_| SessionRequired)?;
    if context.is_empty()
        || context
            .keys()
            .any(|key| !TERMINAL_FIELDS.contains(&key.as_str()))
    {
        return Err(SessionRequired);
    }
    Ok(context)
}

async fn project(
    client: &Client,
    reference: Option<&str>,
) -> Result<Option<String>, OperatorResolutionError> {
    match reference {
        Some(reference) => active_project(client, py_strip(reference))
            .await?
            .map(Some)
            .ok_or_else(|| OperatorResolutionError::ProjectNotFound(reference.to_owned())),
        None => Ok(None),
    }
}

async fn unique_seq_project(client: &Client, reference: &str) -> Result<Option<String>, Error> {
    let digits = reference.strip_prefix('#').unwrap_or(reference);
    if !session_ref::py_isdigit(digits) {
        return Ok(None);
    }
    let Some(seq) = session_ref::py_int(digits)
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
    else {
        return Ok(None);
    };
    let rows = client
        .query(
            "SELECT DISTINCT project_id::text FROM sessions
             WHERE seq_num = $1::bigint AND project_id IS NOT NULL LIMIT 2",
            &[&seq],
        )
        .await?;
    match rows.as_slice() {
        [row] => Ok(Some(row.try_get(0)?)),
        _ => Ok(None),
    }
}
