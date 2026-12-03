//! The internal caller: the service a native family uses to call the Python backend for
//! the caller of the inbound request it is serving.
//!
//! The principal comes only from the [`VerifiedCredential`] admission attached to the
//! inbound request, never from its headers and never from a `Caller` a family builds.
//! Family crates depend on gcore and not on gdaemon, so they cannot name or forge it.
//!
//! The outgoing request drops these headers the family passed: Authorization, Cookie, the
//! front-door proof `x-gobby-front-door`, the break-glass proof `x-gobby-break-glass`, the
//! identity headers `x-gobby-user-id`, `x-gobby-machine-id` and `x-gobby-key-id`, the four
//! session selectors, the two project headers, every `x-gobby-pipeline-execution*` header,
//! the proxy's fixed hop-by-hop set and every field `Connection` names (from the trailers
//! too). It then carries only the verified credential's own set: an API key's identity
//! headers and the front-door proof, the class A cookie, or a bearer with the owner, project
//! and session headers agent admission checked beside it.
//!
//! `X-Gobby-CLI-Internal` and `X-Gobby-Runtime-Grant` stay forwardable. Neither is a
//! credential the front door verifies: family code sets the CLI-internal marker on purpose,
//! as Python's own call path does, and Python verifies a runtime grant against the
//! forwarded credential's principal.
//!
//! Daemon-owned execution has no backend endpoint to call, and the backend cannot verify a
//! forwarded class B cookie, so both are refused before anything is sent.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::body::{Body, HttpBody as _};
use axum::http::header::{AUTHORIZATION, CONTENT_LENGTH, COOKIE};
use axum::http::request::Parts;
use axum::http::{Extensions, HeaderMap, HeaderValue, Request, Response, Uri};
use gobby_core::admission::grant::GrantBearer;
use gobby_core::admission::{Admission, Caller, InternalCall, InternalCallError, OutboundRequest};
use gobby_core::family::{Extensions as ContextExtensions, IDENTITY_ENTRY_HEADERS};
use gobby_core::route_family::BoxFut;
use gobby_core::session_credential::SESSION_SELECTOR_HEADERS;

use super::FrontDoorState;
use super::admission::cookie::{SESSION_COOKIE, class_a_candidate, session_cookie};
use super::auth::{AuthState, FRONT_DOOR_PROOF_HEADER, KeyIdentity, ResolvedKey};
use super::health::BackendState;
use super::proxy::{self, ForwardError};
use crate::startup::StartForm;

/// The project headers a bearer binds beside its session selectors.
const PROJECT_HEADERS: [&str; 2] = ["x-gobby-project-id", "x-gobby-caller-project-id"];

/// The session selectors agent admission checks against a bearer's claims (Python's
/// `_agent_identity_matches`). The terminal-context selector is not checked for a bearer,
/// so it is never bound; it is still stripped from the family's headers.
const BOUND_SELECTOR_HEADERS: [&str; 3] = [
    "x-gobby-session-id",
    "x-gobby-agent-run-id",
    "x-gobby-managed-execution-id",
];

/// The break-glass proof header.
const BREAK_GLASS_HEADER: &str = "x-gobby-break-glass";

/// The prefix of every pipeline execution header.
const PIPELINE_EXECUTION_PREFIX: &str = "x-gobby-pipeline-execution";

/// The exact credential material admission verified on an inbound request, attached to
/// its extensions beside the admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedCredential {
    /// A resolved API key's identity.
    ApiKey(KeyIdentity),
    /// The class A `gobby_session` cookie value admission verified.
    BrowserCookie(String),
    /// The class B `gobby_session` cookie value admission verified.
    BrowserConfinedCookie(String),
    /// A verified agent or session bearer: the whole `Authorization` value, and the owner,
    /// project and session headers admission checked beside it.
    Bearer {
        /// The `Authorization` header value.
        authorization: HeaderValue,
        /// The bound owner, project and session headers.
        bound: HeaderMap,
    },
}

impl VerifiedCredential {
    /// The credential behind the admitted `caller`, read from the request admission just
    /// verified. Break-glass and the in-process classes carry none.
    pub(crate) fn of(
        caller: &Caller,
        headers: &HeaderMap,
        extensions: &Extensions,
    ) -> Option<Self> {
        match caller {
            Caller::ApiKey { .. } => extensions
                .get::<ResolvedKey>()
                .map(|ResolvedKey(identity)| Self::ApiKey(identity.clone())),
            Caller::Browser { .. } => class_a_candidate(headers).map(Self::BrowserCookie),
            Caller::BrowserConfined(_) => session_cookie(headers).map(Self::BrowserConfinedCookie),
            Caller::Agent(_) => Self::bearer(headers),
            // A runtime-grant caller forwards the credential that presented its grant: an
            // agent bearer as a bearer and a front-door identity as its key. Break-glass and
            // a cookie operator carry none.
            Caller::RuntimeGrant(caller) => match &caller.bearer {
                GrantBearer::Agent(_) => Self::bearer(headers),
                GrantBearer::Operator {
                    key_id: Some(_), ..
                } => extensions
                    .get::<ResolvedKey>()
                    .map(|ResolvedKey(identity)| Self::ApiKey(identity.clone())),
                GrantBearer::Operator { key_id: None, .. } | GrantBearer::BreakGlass => None,
            },
            Caller::AgentRenewal(_)
            | Caller::BreakGlass
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. } => None,
        }
    }

    /// The verified bearer: the whole `Authorization` value and the owner, project and
    /// session headers agent admission checked beside it.
    fn bearer(headers: &HeaderMap) -> Option<Self> {
        let authorization = headers.get(AUTHORIZATION)?.clone();
        let mut bound = HeaderMap::new();
        for name in BOUND_SELECTOR_HEADERS.iter().chain(&PROJECT_HEADERS) {
            for value in headers.get_all(*name) {
                bound.append(header_name(name), value.clone());
            }
        }
        Some(Self::Bearer {
            authorization,
            bound,
        })
    }
}

/// A fixed header name, lowercased as the header map stores it.
fn header_name(name: &str) -> axum::http::HeaderName {
    axum::http::HeaderName::from_bytes(name.to_ascii_lowercase().as_bytes())
        .expect("a fixed header name is valid")
}

/// The [`InternalCall`] service over the front door's backend proxy client.
#[derive(Clone)]
pub struct InternalCaller {
    state: FrontDoorState,
}

impl InternalCaller {
    /// The internal caller sending to `state`'s backend target.
    pub fn new(state: FrontDoorState) -> Self {
        Self { state }
    }

    /// The family context extensions holding the service as an `Arc<dyn InternalCall>`:
    /// the backend at `target`, over a proxy client built for the daemon's start `form`,
    /// proving the front door with `auth`'s secret.
    pub(crate) fn extensions(
        target: SocketAddr,
        auth: Arc<AuthState>,
        form: StartForm,
    ) -> ContextExtensions {
        let mut state = FrontDoorState::new(target, BackendState::Down, auth);
        state.client = proxy::client_for(form);
        let service: Arc<dyn InternalCall> = Arc::new(Self::new(state));
        let mut extensions = ContextExtensions::new();
        extensions.insert(service);
        extensions
    }

    /// The outgoing request for `outbound` carrying only `credential`'s set.
    fn request(
        &self,
        credential: &VerifiedCredential,
        outbound: OutboundRequest,
    ) -> Result<Request<Body>, InternalCallError> {
        let OutboundRequest {
            method,
            path,
            query,
            mut headers,
            body,
        } = outbound;
        let removed = strip_identity(&mut headers);
        match credential {
            VerifiedCredential::ApiKey(identity) => {
                if !self.state.auth.stamp_key(&mut headers, identity) {
                    return Err(bad_gateway("the key identity is not a header value"));
                }
            }
            VerifiedCredential::BrowserCookie(token) => {
                let cookie = HeaderValue::from_str(&format!("{SESSION_COOKIE}={token}"))
                    .map_err(|_| bad_gateway("the session cookie is not a header value"))?;
                headers.insert(COOKIE, cookie);
            }
            VerifiedCredential::BrowserConfinedCookie(_) => {
                return Err(InternalCallError::ConfinedUnsupported);
            }
            VerifiedCredential::Bearer {
                authorization,
                bound,
            } => {
                headers.insert(AUTHORIZATION, authorization.clone());
                for (name, value) in bound {
                    headers.append(name, value.clone());
                }
            }
        }
        let target = match query {
            Some(query) => format!("{path}?{query}"),
            None => path,
        };
        let uri: Uri = target
            .parse()
            .map_err(|_| bad_gateway("the outbound path is not a request target"))?;
        // The proxy re-frames the body, so a known length is sent as Content-Length rather
        // than left to chunked framing.
        if let Some(length) = body.size_hint().exact() {
            headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
        }
        // The fields stripped here never reach the proxy's own strip, so their trailers are
        // dropped here, as the proxy does for the names it strips.
        let mut request = Request::new(proxy::strip_trailers(body, removed));
        *request.method_mut() = method;
        *request.uri_mut() = uri;
        *request.headers_mut() = headers;
        Ok(request)
    }
}

impl InternalCall for InternalCaller {
    fn forward<'a>(
        &'a self,
        inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>> {
        Box::pin(async move {
            let Some(credential) = inbound.extensions.get::<VerifiedCredential>() else {
                return Err(InternalCallError::Unbound);
            };
            if let Some(Admission::Admitted(Caller::DaemonOwned { .. })) =
                inbound.extensions.get::<Admission>()
            {
                return Err(InternalCallError::DaemonOwnedUnsupported);
            }
            let request = self.request(credential, outbound)?;
            proxy::try_forward(&self.state, request)
                .await
                .map_err(|error| match error {
                    ForwardError::Unavailable => InternalCallError::Unavailable,
                    ForwardError::BadGateway(error) => {
                        InternalCallError::BadGateway(error.to_string())
                    }
                })
        })
    }
}

/// Removes Authorization, Cookie, the front-door and break-glass proofs, the identity,
/// session selector, project and pipeline execution headers, and the hop-by-hop fields,
/// returning the hop-by-hop and `Connection`-named names for the trailer strip.
fn strip_identity(headers: &mut HeaderMap) -> Vec<axum::http::HeaderName> {
    let removed = proxy::strip_hop_by_hop(headers);
    let fixed = [
        AUTHORIZATION.as_str(),
        COOKIE.as_str(),
        FRONT_DOOR_PROOF_HEADER,
        BREAK_GLASS_HEADER,
    ];
    for name in fixed
        .into_iter()
        .chain(IDENTITY_ENTRY_HEADERS)
        .chain(SESSION_SELECTOR_HEADERS)
        .chain(PROJECT_HEADERS)
    {
        headers.remove(header_name(name));
    }
    let executions: Vec<_> = headers
        .keys()
        .filter(|name| name.as_str().starts_with(PIPELINE_EXECUTION_PREFIX))
        .cloned()
        .collect();
    for name in executions {
        headers.remove(name);
    }
    removed
}

fn bad_gateway(reason: &str) -> InternalCallError {
    InternalCallError::BadGateway(reason.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gobby_core::admission::AgentClaims;

    fn session_caller() -> Caller {
        Caller::Agent(AgentClaims {
            kind: "session".into(),
            session_id: "sess-1".into(),
            project_id: "proj-a".into(),
            machine_id: "machine-1".into(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 1_700_000_000,
            exp: 1_700_003_600,
        })
    }

    #[test]
    fn a_bearer_binds_only_the_headers_agent_admission_checks() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("authorization", "Bearer gobby-agent-v1.e30.c2ln"),
            ("x-gobby-session-id", "sess-1"),
            ("x-gobby-agent-run-id", "run-1"),
            ("x-gobby-managed-execution-id", "exec-1"),
            ("x-gobby-terminal-context", "{\"session_id\":\"sess-1\"}"),
            ("x-gobby-project-id", "proj-a"),
            ("x-gobby-caller-project-id", "proj-a"),
            ("x-request-tag", "tag-1"),
        ] {
            headers.append(header_name(name), HeaderValue::from_static(value));
        }

        let credential = VerifiedCredential::of(&session_caller(), &headers, &Extensions::new());

        let Some(VerifiedCredential::Bearer { bound, .. }) = credential else {
            panic!("an agent caller yields a bearer credential, got {credential:?}");
        };
        let mut names: Vec<&str> = bound.keys().map(|name| name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            vec![
                "x-gobby-agent-run-id",
                "x-gobby-caller-project-id",
                "x-gobby-managed-execution-id",
                "x-gobby-project-id",
                "x-gobby-session-id",
            ]
        );
    }

    #[test]
    fn renewal_caller_forwards_bearer() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("authorization", "Bearer gobby-agent-v1.e30.c2ln"),
            ("x-gobby-session-id", "sess-1"),
            ("x-gobby-project-id", "proj-a"),
        ] {
            headers.append(header_name(name), HeaderValue::from_static(value));
        }
        let Caller::Agent(claims) = session_caller() else {
            panic!("the session caller is an agent");
        };

        let credential =
            |caller: &Caller| VerifiedCredential::of(caller, &headers, &Extensions::new());

        let forwarded = credential(&Caller::AgentRenewal(claims));
        assert!(forwarded.is_some(), "a renewal carries its bearer");
        assert_eq!(forwarded, credential(&session_caller()));
    }
}
