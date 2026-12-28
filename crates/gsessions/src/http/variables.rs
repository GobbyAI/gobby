//! The session variable routes, ported from Python's `routes/sessions/variables.py`.

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, Method, Response, StatusCode};
use axum::routing::post;
use gobby_core::admission::{self, Admission, AgentClaims, Caller, Refusal};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::mutations::{
    PREFIX, body_fields, body_value, bool_error, error, lax_bool, resolve, text_error, unavailable,
    unprocessable,
};
use super::{Stopped, admit, detail, internal_error, json_response};
use crate::family::SessionsHost;
use crate::refs::{python_uuid, resolve_project, resolve_session_ref};
use crate::variables::{
    OperatorSessionVariableWrite, VariableScope, VariableWrite, layered,
    set_operator_session_variable, set_variable, step_variables,
};

/// The agent bridge sends this header on every call it makes for its session.
const WRAPPER_HEADER: &str = "x-gobby-mcp-wrapper-protocol-version";
const TERMINAL_CONTEXT_HEADER: &str = "x-gobby-terminal-context";

pub(super) fn router<S: SessionsHost>() -> Router<S> {
    Router::new()
        .route("/api/sessions/{session_id}/variables/get", post(get::<S>))
        .route("/api/sessions/{session_id}/variables/set", post(set::<S>))
}

pub(super) fn claims(parts: &Parts) -> bool {
    let action = parts
        .uri
        .path()
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.split_once('/'));
    parts.method == Method::POST
        && matches!(action, Some((_, "variables/get" | "variables/set")))
        // Python admits a confined browser to reads only, through its own route list.
        && !matches!(
            admission::of(parts),
            Admission::Admitted(Caller::BrowserConfined(_))
        )
}

/// The agent's claims, or none for an operator.
fn agent(parts: &Parts) -> Result<Option<AgentClaims>, Refusal> {
    let admission = admission::of(parts);
    if let Admission::Admitted(Caller::Agent(claims)) = admission {
        return Ok(Some(claims.clone()));
    }
    match admit(admission)? {
        None => Ok(None),
        Some(_) => Err(Refusal::new(
            StatusCode::FORBIDDEN,
            Some("browser_authority_refused"),
        )),
    }
}

/// The body fields and scope of a request whose `fields` check passes.
async fn decoded(
    headers: &HeaderMap,
    body: Body,
    check: impl FnOnce(&Map<String, Value>) -> Option<Value>,
    last: impl FnOnce(&Map<String, Value>) -> Option<Value>,
) -> Result<(Map<String, Value>, VariableScope), Stopped> {
    let bytes = to_bytes(body, usize::MAX)
        .await
        .map_err(|_| internal_error())?;
    let validated = body_value(headers, &bytes).and_then(|body| {
        let body = body_fields(body).map_err(unprocessable)?;
        let mut errors: Vec<Value> = check(&body).into_iter().collect();
        let scope = match body.get("scope") {
            None => VariableScope::Session,
            Some(scope) if scope == "session" => VariableScope::Session,
            Some(scope) if scope == "step" => VariableScope::Step,
            Some(other) => {
                let expected = "'session' or 'step'";
                let message = format!("Input should be {expected}");
                let mut refused = error("literal_error", json!(["body", "scope"]), &message, other);
                refused["ctx"] = json!({"expected": expected});
                errors.push(refused);
                VariableScope::Session
            }
        };
        errors.extend(last(&body));
        if errors.is_empty() {
            Ok((body, scope))
        } else {
            Err(unprocessable(errors))
        }
    });
    validated.map_err(|(status, body)| Box::new(json_response(status, &body)))
}

/// The session an agent reaches now: the one its live run is mutually bound to in the claimed
/// project, or else the claimed session. A reference to any other session is refused.
async fn bound(pool: &Pool, claims: &AgentClaims, reference: &str) -> Result<Uuid, Stopped> {
    let refused = || {
        Box::new(detail(
            StatusCode::FORBIDDEN,
            "Session does not match agent capability",
        ))
    };
    let (Some(claimed), Some(project)) = (
        python_uuid(&claims.session_id),
        python_uuid(&claims.project_id),
    ) else {
        return Err(refused());
    };
    let run = claims.agent_run_id.as_deref().and_then(python_uuid);
    let child = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query_opt(
                "SELECT child.id FROM agent_runs run
                 JOIN sessions child ON child.id = run.child_session_id
                 WHERE run.id = $1 AND run.status IN ('pending', 'running')
                   AND child.agent_run_id = run.id AND child.project_id = $2",
                &[&run, &project],
            )
            .await
        })
        .await
        .map_err(|_| internal_error())?;
    let bound = child.map_or(claimed, |row| row.get(0));
    if [claimed, bound]
        .iter()
        .any(|id| id.to_string() == reference)
    {
        return Ok(bound);
    }
    match resolve(pool, reference, Some(project)).await {
        Ok(Some(id)) if id == claimed || id == bound => Ok(bound),
        _ => Err(refused()),
    }
}

/// The run an agent names must be live and its caller's own. An agent that names none must
/// have no active run.
async fn check_run(pool: &Pool, claims: &AgentClaims, caller: Uuid) -> Result<(), Stopped> {
    let named = claims.agent_run_id.is_some();
    let run = claims.agent_run_id.as_deref().and_then(python_uuid);
    let active: bool = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            tx.query_one(
                "SELECT EXISTS (SELECT 1 FROM agent_runs WHERE child_session_id = $1
                     AND CASE WHEN $2 THEN id = $3 AND status IN ('pending', 'running')
                              ELSE status IN ('queued', 'pending', 'running') END)",
                &[&caller, &named, &run],
            )
            .await
        })
        .await
        .map_err(|_| internal_error())?
        .get(0);
    match (named, active) {
        (true, true) | (false, false) => Ok(()),
        (true, false) => Err(Box::new(detail(
            StatusCode::FORBIDDEN,
            "Invalid agent run identity",
        ))),
        (false, true) => Err(Box::new(detail(
            StatusCode::FORBIDDEN,
            "Missing agent run identity",
        ))),
    }
}

/// The target session, or the resolver's refusal as the route's answer.
async fn target(pool: &Pool, headers: &HeaderMap, reference: &str) -> Result<Uuid, Stopped> {
    // The project a bare `#N` is read in, by ID or name.
    let project = ["x-gobby-project-id", "x-gobby-caller-project-id"]
        .iter()
        .filter_map(|name| headers.get(*name)?.to_str().ok())
        .find(|project| !project.is_empty());
    let resolved = pool
        .transaction(None, async |tx| -> Result<_, TransactionError> {
            let project = match project {
                Some(project) => match python_uuid(project) {
                    Some(id) => Some(id),
                    None => resolve_project(tx, project).await?,
                },
                None => None,
            };
            let found = resolve_session_ref(tx, reference, project).await?;
            Ok(found.or_python_error(reference, project))
        })
        .await
        .map_err(|_| internal_error())?;
    resolved.map_err(|error| {
        Box::new(json_response(
            StatusCode::OK,
            &json!({"success": false, "error": error}),
        ))
    })
}

async fn get<S: SessionsHost>(
    State(host): State<S>,
    Path(reference): Path<String>,
    request: Request,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    get_answer(&host, &reference, &parts, body)
        .await
        .unwrap_or_else(|refused| *refused)
}

async fn get_answer<S: SessionsHost>(
    host: &S,
    reference: &str,
    parts: &Parts,
    body: Body,
) -> Result<Response<Body>, Stopped> {
    let agent = agent(parts).map_err(Refusal::into_response)?;
    let (body, scope) = decoded(
        &parts.headers,
        body,
        |body| text_error(body, "name", false),
        |body| bool_error("brief", body.get("brief")?),
    )
    .await?;
    let services = host.session_services().ok_or_else(unavailable)?;
    let pool = services.pool();
    let reference = match &agent {
        Some(claims) => bound(pool, claims, reference).await?.to_string(),
        None => reference.to_owned(),
    };
    let session_id = target(pool, &parts.headers, &reference).await?;
    let variables = pool
        .transaction(None, async |tx| -> Result<_, SessionVariableError> {
            Ok(match scope {
                VariableScope::Session => Some(layered(tx, session_id).await?),
                VariableScope::Step => step_variables(tx, session_id).await?,
            })
        })
        .await
        .map_err(|_| internal_error())?;
    let scope = match scope {
        VariableScope::Session => "session",
        VariableScope::Step => "step",
    };
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty());
    let brief = body.get("brief").and_then(lax_bool).unwrap_or(true);
    let answer = match (variables, name) {
        (None, _) => {
            json!({"success": false, "error": "No agent-step instance found for session"})
        }
        (Some(variables), Some(name)) => {
            let value = lookup(&variables, name);
            json!({
                "success": true,
                "session_id": session_id,
                "variable": name,
                "value": value,
                "exists": value.is_some(),
                "scope": scope,
            })
        }
        (Some(variables), None) if brief => {
            let mut names: Vec<_> = variables.keys().collect();
            names.sort_unstable();
            json!({"success": true, "session_id": session_id, "names": names, "scope": scope})
        }
        (Some(variables), None) => json!({
            "success": true,
            "session_id": session_id,
            "variables": variables,
            "scope": scope,
        }),
    };
    Ok(json_response(StatusCode::OK, &answer))
}

/// The variable of that exact name, or the value a dotted path names inside objects.
fn lookup<'a>(variables: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    variables.get(name).or_else(|| {
        let mut keys = name.split('.');
        let first = variables.get(keys.next()?)?;
        keys.try_fold(first, |value, key| value.as_object()?.get(key))
    })
}

async fn set<S: SessionsHost>(
    State(host): State<S>,
    Path(reference): Path<String>,
    request: Request,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    set_answer(&host, &reference, &parts, body)
        .await
        .unwrap_or_else(|refused| *refused)
}

async fn set_answer<S: SessionsHost>(
    host: &S,
    reference: &str,
    parts: &Parts,
    body: Body,
) -> Result<Response<Body>, Stopped> {
    let agent = agent(parts).map_err(Refusal::into_response)?;
    let (mut body, scope) = decoded(
        &parts.headers,
        body,
        |body| text_error(body, "name", true),
        |_| None,
    )
    .await?;
    let (Some(services), Some(definitions)) = (host.session_services(), host.definitions()) else {
        return Err(Box::new(unavailable()));
    };
    let pool = services.pool();
    // Admission has held an agent's identity headers to its claims, and refuses a session
    // header beside a key or break-glass. No operator credential names a calling session.
    let (caller, reference) = match &agent {
        Some(claims) => {
            let bound = bound(pool, claims, reference).await?;
            check_run(pool, claims, bound).await?;
            (Some(bound), bound.to_string())
        }
        None if parts.headers.contains_key(WRAPPER_HEADER) => {
            return Err(Box::new(session_required(&parts.headers)));
        }
        None => (None, reference.to_owned()),
    };
    let target = target(pool, &parts.headers, &reference).await?;
    let value = body.remove("value").unwrap_or_default();
    let name = body.get("name").and_then(Value::as_str).unwrap_or_default();
    let result = if caller.is_none()
        && scope == VariableScope::Session
        && host.proves_operator_variable_write(parts).await
    {
        set_operator_session_variable(
            pool,
            OperatorSessionVariableWrite {
                name,
                value,
                target,
            },
        )
        .await
    } else {
        set_variable(
            pool,
            definitions.as_ref(),
            caller,
            VariableWrite {
                name,
                value,
                target,
                scope,
            },
        )
        .await
    };
    match result {
        Ok(answer) => Ok(json_response(StatusCode::OK, &answer)),
        Err(_) => Err(Box::new(internal_error())),
    }
}

/// Python's answer to a bridge call whose calling session does not resolve.
fn session_required(headers: &HeaderMap) -> Response<Body> {
    json_response(
        StatusCode::CONFLICT,
        &json!({"detail": {
            "success": false,
            "error_code": "SESSION_REQUIRED",
            "error": "Wrapper caller session could not be resolved",
            "terminal_context_seen": headers.contains_key(TERMINAL_CONTEXT_HEADER),
        }}),
    )
}
