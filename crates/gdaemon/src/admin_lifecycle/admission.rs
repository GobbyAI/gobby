use std::borrow::Cow;
use std::fmt;

use axum::body::{Body, to_bytes};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, HeaderName, Response, StatusCode, request::Parts};
use bytes::Bytes;
use gobby_core::admission::{Admission, Caller as Admitted, is_py_space};
use gobby_core::break_glass;
use gobby_core::session_credential::SESSION_SELECTOR_HEADERS;
use serde_json::json;

use super::bodies::{LOGIN_GUIDANCE, MANAGED_ACTIVATION_REFUSED, refusal, response, unavailable};
use super::handlers::RESTART_FLAGS;
use super::ports::{AdminLifecyclePorts, ManagedRequest, ManagedVerdict, SignedHeaders};
use super::{LEASE_HANDOFF_PATH, RESTART_PATH, SHUTDOWN_PATH};
use crate::front_door::FrontDoorState;
use crate::front_door::admission::cookie::{
    BROWSER_COOKIE_PREFIX, bearer_token, class_a_candidate, session_cookie,
};
use crate::front_door::admission::{SIGNED_HEADERS, is_signed_restart};
use crate::front_door::auth::authenticated_headers;
use crate::front_door::pre_proof::within_pre_proof_deadline;

const MANAGED_IDENTITY_HEADERS: [&str; 5] = [
    "x-gobby-caller-project-id",
    "x-gobby-project-id",
    "x-gobby-session-id",
    "x-gobby-agent-run-id",
    "x-gobby-managed-execution-id",
];
/// The bound on a signed request's body, which its MAC binds; a larger body is refused 401
/// `signed_request_rejected` (R6, D124 (3)).
pub(crate) const MAX_MANAGED_BODY: usize = 1024 * 1024;

/// The authenticated principal and the reusable credential, if any, for the protected-run read.
/// Its `Debug` names the variant and never the credential.
#[derive(PartialEq, Eq)]
pub enum Caller {
    ApiKey(HeaderMap),
    BreakGlass(String),
    Cookie(String),
    Signed,
    Managed,
}

impl fmt::Debug for Caller {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ApiKey(_) => "ApiKey(..)",
            Self::BreakGlass(_) => "BreakGlass(..)",
            Self::Cookie(_) => "Cookie(..)",
            Self::Signed => "Signed",
            Self::Managed => "Managed",
        })
    }
}

/// Admit an admin row after the front door has authenticated and stamped the request headers.
///
/// The principal is the one shared admission verified and attached to the request: this
/// claim never re-reads a credential admission already decided, so a managed bearer is never
/// replaced by a cookie beside it, the break-glass file is read once and the session row is
/// looked up once, both by admission. A request with no attached verdict answers the typed 503.
/// The signed restart is the one credential admission defers, and this claim verifies it.
pub async fn admit(
    state: &FrontDoorState,
    ports: &AdminLifecyclePorts,
    parts: &Parts,
    body: Body,
) -> Result<Caller, Box<Response<Body>>> {
    let headers = &parts.headers;
    let path = parts.uri.path();
    let bearer = agent_bearer(headers);
    let bearer = bearer.as_deref();
    // Signed first, as Python's middleware selects it: without a browser-testing cookie, any
    // signed header on the signed restart route hands the whole credential decision to the
    // signed verifier. No bearer-presence, selector or ordinary credential rule answers first.
    if signed_selected(parts) {
        let caller = if bearer.is_some() {
            Caller::Managed
        } else {
            Caller::Signed
        };
        return admit_managed(state, ports, parts, body, bearer, caller).await;
    }
    let cookie = session_cookie(headers);
    let browser_cookie = cookie
        .as_deref()
        .is_some_and(|value| value.starts_with(BROWSER_COOKIE_PREFIX));
    let principal = principal(state, parts)?;
    let break_glass = match principal {
        Some(Principal::BreakGlass) => headers
            .get(break_glass::HEADER)
            .and_then(|value| value.to_str().ok()),
        Some(Principal::ApiKey | Principal::Browser | Principal::Agent) | None => None,
    };
    // Admission reads only the first `Authorization` value, so a second one could carry a
    // principal it never verified.
    let repeated_authorization = headers.get_all(AUTHORIZATION).iter().nth(1).is_some();
    if repeated_authorization || (bearer.is_some() && !restart_intent(parts)) {
        return Err(Box::new(presence_refusal(path)));
    }

    let api_key = principal == Some(Principal::ApiKey);
    if api_key || break_glass.is_some() {
        refuse_session_selector(headers)?;
    }
    if browser_cookie {
        return Err(Box::new(browser_authority_refused()));
    }
    if let Some(bearer) = bearer {
        // Managed admission answers only a bearer shared admission verified as an agent, or
        // one presented beside a verified API key.
        return match principal {
            Some(Principal::BreakGlass) => break_glass
                .map(|credential| Caller::BreakGlass(credential.to_owned()))
                .ok_or_else(|| Box::new(missing_auth())),
            Some(Principal::Agent | Principal::ApiKey) => {
                admit_managed(state, ports, parts, body, Some(bearer), Caller::Managed).await
            }
            Some(Principal::Browser) => Err(Box::new(presence_refusal(path))),
            None => Err(Box::new(missing_auth())),
        };
    }
    match principal {
        None => Err(Box::new(missing_auth())),
        Some(Principal::ApiKey) => Ok(Caller::ApiKey(copy_headers(
            headers,
            authenticated_headers(),
        ))),
        Some(Principal::BreakGlass) => break_glass
            .map(|credential| Caller::BreakGlass(credential.to_owned()))
            .ok_or_else(|| Box::new(missing_auth())),
        Some(Principal::Browser) => {
            // Shared admission verified this token once; reading the session row again would
            // be a second lookup. The protected-run read sends it on as a header, so it keeps
            // only the bytes a minted token has.
            let Some(cookie) = class_a_candidate(headers) else {
                return Err(Box::new(missing_auth()));
            };
            if !cookie.is_empty()
                && cookie
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            {
                return Ok(Caller::Cookie(cookie));
            }
            Err(Box::new(refusal(
                StatusCode::UNAUTHORIZED,
                LOGIN_GUIDANCE,
                "session_invalid",
            )))
        }
        // An agent principal whose first `Authorization` value is no agent token.
        Some(Principal::Agent) => Err(Box::new(presence_refusal(path))),
    }
}

/// Require an operator credential before the checked route reads its stop identity.
pub(super) fn checked_operator(
    state: &FrontDoorState,
    parts: &Parts,
) -> Result<Caller, Box<Response<Body>>> {
    let headers = &parts.headers;
    let principal = principal(state, parts)?.ok_or_else(|| Box::new(missing_auth()))?;
    if headers.get_all(AUTHORIZATION).iter().nth(1).is_some() || agent_bearer(headers).is_some() {
        return Err(Box::new(presence_refusal(parts.uri.path())));
    }
    if session_cookie(headers).is_some_and(|value| value.starts_with(BROWSER_COOKIE_PREFIX)) {
        return Err(Box::new(browser_authority_refused()));
    }
    match principal {
        Principal::ApiKey => {
            refuse_session_selector(headers)?;
            Ok(Caller::ApiKey(copy_headers(
                headers,
                authenticated_headers(),
            )))
        }
        Principal::BreakGlass => {
            refuse_session_selector(headers)?;
            headers
                .get(break_glass::HEADER)
                .and_then(|value| value.to_str().ok())
                .map(|value| Caller::BreakGlass(value.to_owned()))
                .ok_or_else(|| Box::new(missing_auth()))
        }
        Principal::Browser => Err(Box::new(browser_authority_refused())),
        Principal::Agent => Err(Box::new(presence_refusal(parts.uri.path()))),
    }
}

fn refuse_session_selector(headers: &HeaderMap) -> Result<(), Box<Response<Body>>> {
    if SESSION_SELECTOR_HEADERS
        .iter()
        .any(|name| headers.contains_key(*name))
    {
        return Err(Box::new(refusal(
            StatusCode::FORBIDDEN,
            "Session selection requires a credential bound to that session",
            "session_requires_bound_credential",
        )));
    }
    Ok(())
}

/// A caller class shared admission verified that the admin rows serve.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Principal {
    ApiKey,
    BreakGlass,
    Browser,
    Agent,
}

/// The served principal shared admission attached to the request, `None` when admission did
/// not admit it. A request with no attached verdict never passed admission, so it is the
/// typed 503 and never a credential refusal. Every caller class the rows do not serve is
/// refused here, each by its own arm.
fn principal(
    state: &FrontDoorState,
    parts: &Parts,
) -> Result<Option<Principal>, Box<Response<Body>>> {
    let caller = match parts.extensions.get::<Admission>() {
        Some(Admission::Admitted(caller)) => caller,
        Some(Admission::Unauthenticated | Admission::Rejected(_)) => return Ok(None),
        None => return Err(Box::new(unavailable(state))),
    };
    match caller {
        Admitted::ApiKey { .. } => Ok(Some(Principal::ApiKey)),
        Admitted::BreakGlass => Ok(Some(Principal::BreakGlass)),
        Admitted::Browser { .. } => Ok(Some(Principal::Browser)),
        Admitted::Agent(_) => Ok(Some(Principal::Agent)),
        Admitted::BrowserConfined(_) => Err(Box::new(browser_authority_refused())),
        Admitted::AgentRenewal(_) => Err(Box::new(route_not_permitted())),
        Admitted::RuntimeGrant(_) => Err(Box::new(route_not_permitted())),
        Admitted::Internal { .. } => Err(Box::new(route_not_permitted())),
        Admitted::DaemonOwned { .. } => Err(Box::new(route_not_permitted())),
    }
}

/// Whether the row restarts the daemon: the restart route, or a shutdown that asks the
/// supervisor to restart it.
fn restart_intent(parts: &Parts) -> bool {
    restart_intent_target(
        parts.uri.path(),
        parts.uri.query().unwrap_or_default().as_bytes(),
    )
}

pub(super) fn restart_intent_target(path: &str, query: &[u8]) -> bool {
    path == RESTART_PATH
        || (path == SHUTDOWN_PATH
            && query_value(query, "restart_supervisor")
                .as_deref()
                .and_then(bool_value)
                == Some(true))
}

fn missing_auth() -> Response<Body> {
    refusal(StatusCode::UNAUTHORIZED, LOGIN_GUIDANCE, "missing_auth")
}

fn browser_authority_refused() -> Response<Body> {
    refusal(
        StatusCode::FORBIDDEN,
        "Request rejected",
        "browser_authority_refused",
    )
}

fn route_not_permitted() -> Response<Body> {
    refusal(
        StatusCode::UNAUTHORIZED,
        "Request rejected",
        "route_not_permitted",
    )
}

fn presence_refusal(path: &str) -> Response<Body> {
    if path == LEASE_HANDOFF_PATH {
        route_not_permitted()
    } else {
        response(
            StatusCode::FORBIDDEN,
            json!({"detail": MANAGED_ACTIVATION_REFUSED}),
        )
    }
}

/// The agent token in the first `Authorization` value, split as shared admission splits it.
fn agent_bearer(headers: &HeaderMap) -> Option<String> {
    let token = bearer_token(headers).flatten()?;
    let token = token.trim_end_matches(is_py_space);
    token
        .starts_with("gobby-agent-v1.")
        .then(|| token.to_owned())
}

fn copy_headers(headers: &HeaderMap, names: impl IntoIterator<Item = &'static str>) -> HeaderMap {
    let mut selected = HeaderMap::new();
    for name in names {
        for value in headers.get_all(name) {
            selected.append(HeaderName::from_static(name), value.clone());
        }
    }
    selected
}

/// The predicate front-door admission defers by, so this claim verifies exactly the
/// requests admission left unread.
fn has_signed_restart_headers(parts: &Parts) -> bool {
    is_signed_restart(&parts.method, parts.uri.path(), &parts.headers)
}

/// Whether the signed verifier owns the request's credential decision: a signed header on the
/// signed restart route, with no browser-testing cookie.
pub(crate) fn signed_selected(parts: &Parts) -> bool {
    let browser_cookie = session_cookie(&parts.headers)
        .is_some_and(|value| value.starts_with(BROWSER_COOKIE_PREFIX));
    !browser_cookie && has_signed_restart_headers(parts)
}

/// Refuses a request the signed verifier owns whose signed set is malformed. The shape is the
/// verifier's first check and reads only the request head, so it answers ahead of the
/// shutdown gate and the worker readiness check.
pub(crate) fn refuse_malformed_signed(parts: &Parts) -> Result<(), Box<Response<Body>>> {
    if signed_selected(parts) && signed_shape(parts).is_none() {
        return Err(Box::new(signed_rejected()));
    }
    Ok(())
}

/// The signed set's shape: all three headers present and nonempty, and no restart flag
/// repeated. The MAC binds the sorted query pairs, not the last occurrence the handler reads,
/// so a repeated restart flag is refused before the proof is checked or its nonce spent.
/// Python's signer never repeats one. `None` is refused as `signed_rejected`.
fn signed_shape(parts: &Parts) -> Option<SignedHeaders> {
    let signed = signed_headers(&parts.headers)?;
    (!repeats_any(parts, &RESTART_FLAGS)).then_some(signed)
}

fn signed_headers(headers: &HeaderMap) -> Option<SignedHeaders> {
    let get = |name| {
        let value = headers.get(name)?.to_str().ok()?;
        (!value.is_empty()).then(|| value.to_owned())
    };
    let [payload, nonce, mac] = SIGNED_HEADERS;
    Some(SignedHeaders {
        payload: get(payload)?,
        nonce: get(nonce)?,
        mac: get(mac)?,
    })
}

async fn admit_managed(
    state: &FrontDoorState,
    ports: &AdminLifecyclePorts,
    parts: &Parts,
    body: Body,
    bearer: Option<&str>,
    caller: Caller,
) -> Result<Caller, Box<Response<Body>>> {
    let (signed, body) = if has_signed_restart_headers(parts) {
        let signed = signed_shape(parts).ok_or_else(|| Box::new(signed_rejected()))?;
        let body = within_pre_proof_deadline(to_bytes(body, MAX_MANAGED_BODY))
            .await
            .and_then(Result::ok)
            .ok_or_else(|| Box::new(signed_rejected()))?;
        (Some(signed), body)
    } else {
        // Bearer verification reads only the header and request target.
        (None, Bytes::new())
    };
    let request = ManagedRequest {
        method: parts.method.clone(),
        raw_path: parts.uri.path().to_owned(),
        raw_query: Bytes::copy_from_slice(parts.uri.query().unwrap_or_default().as_bytes()),
        body,
        signed,
        bearer: bearer.map(str::to_owned),
        identity: copy_headers(&parts.headers, MANAGED_IDENTITY_HEADERS),
    };
    match ports.managed.admit(request).await {
        Ok(ManagedVerdict::Admitted) => Ok(caller),
        Ok(ManagedVerdict::Refused { status, body }) => Err(Box::new(response(status, body))),
        Err(_) => Err(Box::new(unavailable(state))),
    }
}

fn signed_rejected() -> Response<Body> {
    refusal(
        StatusCode::UNAUTHORIZED,
        "Request rejected",
        "signed_request_rejected",
    )
}

/// FastAPI takes the last occurrence of a scalar query argument.
pub(crate) fn query_arg<'a>(parts: &'a Parts, name: &str) -> Option<Cow<'a, str>> {
    query_value(parts.uri.query()?.as_bytes(), name)
}

fn query_value<'a>(query: &'a [u8], name: &str) -> Option<Cow<'a, str>> {
    form_urlencoded::parse(query)
        .filter_map(|(key, value)| (key == name).then_some(value))
        .last()
}

/// Whether the query names any of `names` more than once, keys decoded as [`query_arg`]
/// reads them.
fn repeats_any(parts: &Parts, names: &[&str]) -> bool {
    let Some(query) = parts.uri.query() else {
        return false;
    };
    names.iter().any(|name| {
        form_urlencoded::parse(query.as_bytes())
            .filter(|(key, _)| key == name)
            .nth(1)
            .is_some()
    })
}

pub(crate) fn bool_value(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "on" | "t" | "true" | "y" | "yes" => Some(true),
        "0" | "off" | "f" | "false" | "n" | "no" => Some(false),
        _ => None,
    }
}
