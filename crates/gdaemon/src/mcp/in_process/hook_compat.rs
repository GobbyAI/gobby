//! The compatibility leg of a verified local hook call.

use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, Request};
use gobby_core::admission::AgentClaims;
use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_core::capability_token::SESSION_TOKEN_KIND;
use gobby_workflows::engine::driver::SessionBinding;
use uuid::Uuid;

use super::{InProcessDispatchError, Map, Pool, Value, compat_error, tool_result};
use crate::codex_thread_credential::{SessionTokenSubject, issue_bound_session_token};
use crate::front_door::admission::agent::{
    ACTIVE_AGENT_RUN_STATUSES, AGENT_RUN_HEADER, CALLER_PROJECT_HEADER, LIVE_SESSION_STATUSES,
    MANAGED_EXECUTION_HEADER, SESSION_HEADER, login_capable,
};
use crate::front_door::internal_call::VerifiedCredential;
use crate::mcp::compat_client::{CallReq, CompatClient, DecidedPair};

pub(crate) const DEFAULT_CREDENTIAL_TTL: i64 = 30;
pub(crate) const HOOK_NO_CALLER: &str = "hook_no_caller";

#[derive(Clone, Copy)]
pub(crate) struct HookProxyCall<'a> {
    pub agent: Option<&'a AgentClaims>,
    /// `None` keeps the call inside the daemon: it is never sent to the compatibility endpoint.
    pub credential_ttl: Option<i64>,
    pub rule_arguments: Option<&'a Map<String, Value>>,
    pub timeout: Option<Duration>,
}

#[cfg(test)]
impl Default for HookProxyCall<'_> {
    fn default() -> Self {
        Self {
            agent: None,
            credential_ttl: Some(DEFAULT_CREDENTIAL_TTL),
            rule_arguments: None,
            timeout: None,
        }
    }
}

pub(super) enum Owner {
    Session,
    Run(String),
    Managed(String),
}

/// Who owns the bound row now, or `None` when it is not live or not the verified agent's.
pub(super) async fn live_owner(
    db: &Pool,
    session: &SessionBinding,
    agent: Option<&AgentClaims>,
) -> Option<Owner> {
    let client = db.get().await.ok()?;
    let row = client
        .query_opt(
            "SELECT s.status, s.agent_run_id, r.status FROM sessions s
         LEFT JOIN agent_runs r ON r.id = s.agent_run_id
         WHERE s.id = $1 AND s.project_id = $2 AND s.machine_id = $3",
            &[
                &session.session_id,
                &session.project_id,
                &session.machine_id,
            ],
        )
        .await
        .ok()??;
    let status: String = row.try_get(0).ok()?;
    if !LIVE_SESSION_STATUSES.contains(&status.as_str()) {
        return None;
    }
    let run: Option<Uuid> = row.try_get(1).ok()?;
    let run = run.map(|run| run.to_string());
    if let Some(agent) = agent {
        let names = |claim: &str, id: Uuid| Uuid::parse_str(claim).is_ok_and(|claim| claim == id);
        if !names(&agent.session_id, session.session_id)
            || !names(&agent.project_id, session.project_id)
            || !names(&agent.machine_id, session.machine_id)
            || agent.agent_run_id != run
        {
            return None;
        }
        if let Some(execution) = &agent.managed_execution_id {
            if run.is_some() || !login_capable(&client, execution).await.ok()? {
                return None;
            }
            return Some(Owner::Managed(execution.clone()));
        }
    }
    if let Some(run) = run {
        let status: Option<String> = row.try_get(2).ok()?;
        return ACTIVE_AGENT_RUN_STATUSES
            .contains(&status?.as_str())
            .then_some(Owner::Run(run));
    }
    Some(Owner::Session)
}

pub(super) async fn call(
    client: &CompatClient,
    db: &Pool,
    session: &SessionBinding,
    (server, tool): (&str, &str),
    args: Map<String, Value>,
    options: HookProxyCall<'_>,
) -> Result<Value, InProcessDispatchError> {
    let deadline = options
        .timeout
        .map(|timeout| tokio::time::Instant::now() + timeout);
    let no_caller = InProcessDispatchError::Refused {
        status: 403,
        code: HOOK_NO_CALLER,
    };
    if !session.agent_matches {
        return Err(no_caller);
    }
    let credential_ttl = options
        .credential_ttl
        .filter(|ttl| (1..=60).contains(ttl))
        .ok_or(InProcessDispatchError::NoOutboundForm)?;
    let home = client
        .capability_home()
        .ok_or(InProcessDispatchError::NoOutboundForm)?
        .to_owned();
    let key = tokio::task::spawn_blocking(move || read_capability_signing_key(&home))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(InProcessDispatchError::NoOutboundForm)?;
    let owner = live_owner(db, session, options.agent)
        .await
        .ok_or(no_caller)?;
    let (session_id, project_id, machine_id) = (
        session.session_id.to_string(),
        session.project_id.to_string(),
        session.machine_id.to_string(),
    );
    let mut bound = HeaderMap::new();
    let header = |value: &str| {
        HeaderValue::from_str(value).map_err(|_| InProcessDispatchError::NoOutboundForm)
    };
    bound.insert(SESSION_HEADER, header(&session_id)?);
    bound.insert(CALLER_PROJECT_HEADER, header(&project_id)?);
    let subject = match &owner {
        Owner::Session => SessionTokenSubject::Session {
            kind: SESSION_TOKEN_KIND,
        },
        Owner::Run(run) => {
            bound.insert(AGENT_RUN_HEADER, header(run)?);
            SessionTokenSubject::Run { agent_run_id: run }
        }
        Owner::Managed(execution) => {
            bound.insert(MANAGED_EXECUTION_HEADER, header(execution)?);
            SessionTokenSubject::Managed {
                managed_execution_id: execution,
            }
        }
    };
    let timeout =
        deadline.map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()));
    if timeout.is_some_and(|timeout| timeout.is_zero()) {
        return Err(InProcessDispatchError::Timeout);
    }
    let mut authorization = {
        let token = issue_bound_session_token(
            &key,
            (&machine_id, &session_id, &project_id),
            subject,
            credential_ttl,
        )
        .map_err(|_| InProcessDispatchError::NoOutboundForm)?;
        header(&format!("Bearer {token}"))?
    };
    authorization.set_sensitive(true);
    let mut request = Request::new(()).into_parts().0;
    request.extensions.insert(VerifiedCredential::Bearer {
        authorization,
        bound,
    });
    let call = CallReq {
        surface: "mcp".into(),
        server_name: server.to_owned(),
        tool_name: tool.to_owned(),
        arguments: Value::Object(args),
        body: None,
        decided: Some(DecidedPair {
            session_id: Some(session_id.clone()),
            project_id: Some(project_id.clone()),
        }),
        session_id: Some(session_id),
        project_id: Some(project_id),
        prepared: None,
        timeout: timeout.map(|timeout| timeout.as_secs_f64()),
        cli_internal: false,
    };
    let mut reply = client.call(&request, call).await.map_err(compat_error)?;
    tool_result(std::mem::take(&mut reply.reply))
}
