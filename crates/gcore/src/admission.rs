//! The verified admission the front door attaches to every natively claimed request.
//!
//! An admission has exactly three outcomes: the caller was admitted with a class, no
//! credential was presented on a path that allows that, or the request is refused. A
//! family reads the per-request value with [`of`]. A missing value is a wiring bug and
//! reads as a refusal, never as an API key, so an unclassified caller fails closed.

use std::borrow::Cow;
use std::future::Future;

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Response, StatusCode};
use serde::Serialize;

use crate::route_family::BoxFut;

mod dispatch;
pub mod grant;
mod json_body;
mod node;
mod peer;
mod run_fact;
mod selectors;

pub use dispatch::{DispatchAuthority, InProcessDispatch, InProcessDispatchError};
pub use json_body::{
    DecodeError, RepeatedJson, is_py_space, json_decode_error, json_media_type, json_text, py_strip,
};
pub use node::{
    ApiKeyIdentity, AuthorityUnavailable, CHECKOUT_MARKER_LIMIT_KEY, ClassBLookup,
    NODE_ADMISSION_PATH, NodeAdmissionAuthority, NodeAdmissionReply, NodeAdmissionRequest,
    NodeAdmissionTransport, NodeAdmitted, NodeCheckoutBinding, NodeCredential, NodeCredentialKind,
    NodeTransportError, browser_route_allowed, checkout_marker_limit,
};
pub use peer::{
    PeerClaimant, PendingSocketPeer, ProcessStart, SocketPeerProbe, VerifiedCredentialIssuer,
    VerifiedSocketPeer, verified_credential_issuer, verified_socket_peer,
};
pub use run_fact::{RUN_LINEAGE_DEPTH_LIMIT, RunFactError, verify_run_fact};
pub use selectors::{query_pairs, selectors_match};

pub use crate::mcp::LauncherScope;

/// Python's login guidance, the message for a refusal with no code or with one of the
/// codes `missing_auth`, `invalid_token` and `session_invalid`.
pub const LOGIN_GUIDANCE: &str = "Authentication required. CLI clients need an API key in \
     bootstrap.yaml and gdaemon (run 'gobby auth login'). Browsers: log in.";

/// The message for a refusal whose code carries no login guidance.
pub const REQUEST_REJECTED: &str = "Request rejected";

/// The code an absent admission reads with.
pub const ADMISSION_UNAVAILABLE: &str = "admission_unavailable";

/// The message for a class B session's refusal that names another project. It carries no
/// code, as Python's middleware renders it.
pub const BROWSER_PROJECT_MISMATCH: &str = "Browser project mismatch";

/// The admission decision for one request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Admission {
    /// The credential was verified and the caller has a class.
    Admitted(Caller),
    /// No credential, on a path where that is not refused.
    Unauthenticated,
    /// The request is refused with this answer.
    Rejected(Refusal),
}

/// A refusal, rendered as `{"error": message, "code": code}`. A 404 with no code is
/// FastAPI's not-found answer instead, rendered as `{"detail": message}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The response status.
    pub status: StatusCode,
    /// The machine-readable code. `None` omits the `code` key from the body.
    pub code: Option<&'static str>,
    /// The human-readable message.
    pub message: Cow<'static, str>,
}

/// A verified caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    /// A resolved API key, the bootstrap machine key included.
    ApiKey {
        /// The user the key belongs to.
        user_id: String,
        /// The machine the key was issued to.
        machine_id: String,
        /// The key's id.
        key_id: String,
    },
    /// A loopback caller presenting the break-glass header.
    BreakGlass,
    /// A `gobby_session` cookie backed by a live `auth_sessions` row.
    Browser {
        /// The signed-in user.
        user_id: String,
    },
    /// A class B cookie confined to one project and run.
    BrowserConfined(Confinement),
    /// A `gobby-agent-v1` bearer of any kind, session tokens included.
    Agent(AgentClaims),
    /// An expired `gobby-agent-v1` bearer of a live run, presented from its own seat to
    /// renew itself; produced only on the runtime handshake.
    AgentRenewal(AgentClaims),
    /// A runtime grant presented on a route its family binds, with the credential that
    /// presented it.
    RuntimeGrant(Box<grant::RuntimeGrantCaller>),
    /// An in-process call a native family makes; never produced from a request.
    Internal {
        /// The family making the call.
        family: &'static str,
        /// The caller the family acts for, if any.
        on_behalf: Option<Box<Caller>>,
    },
    /// Execution the daemon owns, with no principal; never produced from a request. The
    /// variant is public and constructible; [`Caller::daemon_owned`] is the constructor
    /// that derives its launcher scope from a verified caller.
    DaemonOwned {
        /// The pipeline execution the work belongs to, if any.
        pipeline_execution_id: Option<String>,
        /// The caller scope inherited from the request that launched the work.
        launcher: LauncherScope,
    },
}

/// The class of a [`Caller`], one per variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallerClass {
    /// [`Caller::ApiKey`].
    ApiKey,
    /// [`Caller::BreakGlass`].
    BreakGlass,
    /// [`Caller::Browser`].
    Browser,
    /// [`Caller::BrowserConfined`].
    BrowserConfined,
    /// [`Caller::Agent`].
    Agent,
    /// [`Caller::AgentRenewal`].
    AgentRenewal,
    /// [`Caller::RuntimeGrant`].
    RuntimeGrant,
    /// [`Caller::Internal`].
    Internal,
    /// [`Caller::DaemonOwned`].
    DaemonOwned,
}

/// What a confined class B cookie is bound to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confinement {
    /// The user the cookie was minted for.
    pub user_id: String,
    /// The one project the caller may address.
    pub project_id: String,
    /// The session the cookie is bound to, if any.
    pub session_id: Option<String>,
    /// The agent run the cookie is bound to, if any.
    pub run_id: Option<String>,
    /// Expiry, in Unix seconds.
    pub expires_at: i64,
}

/// The verified claims of a `gobby-agent-v1` token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentClaims {
    /// The token kind. Only `session` is special.
    pub kind: String,
    /// The session the token belongs to.
    pub session_id: String,
    /// The project the token belongs to.
    pub project_id: String,
    /// The machine the token was minted on.
    pub machine_id: String,
    /// The owning agent run, for run-owned kinds.
    pub agent_run_id: Option<String>,
    /// The owning managed execution, for execution-owned kinds.
    pub managed_execution_id: Option<String>,
    /// Issued at, in Unix seconds.
    pub iat: i64,
    /// Expiry, in Unix seconds.
    pub exp: i64,
}

/// A request a native family sends to the Python backend for the caller of the inbound
/// request it is serving. It holds no identity: the principal comes only from what the
/// front door verified on the inbound request.
#[derive(Debug)]
pub struct OutboundRequest {
    /// The request method.
    pub method: Method,
    /// The backend path.
    pub path: String,
    /// The query string, without the `?`.
    pub query: Option<String>,
    /// Headers that carry no identity, credential, selector or execution. The CLI-internal
    /// marker and a runtime grant are the exceptions a family may set on purpose: they are
    /// forwarded, and the backend checks a grant against the forwarded credential.
    pub headers: HeaderMap,
    /// The request body.
    pub body: Body,
}

/// Why an internal call was not sent, or got no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InternalCallError {
    /// The inbound request carries no credential the front door verified.
    Unbound,
    /// Daemon-owned execution has no backend endpoint to call.
    DaemonOwnedUnsupported,
    /// A class B credential confines its caller to native surfaces: the backend cannot
    /// verify a forwarded class B cookie.
    ConfinedUnsupported,
    /// The backend refused the connection.
    Unavailable,
    /// The request could not be sent or the backend answered malformed.
    BadGateway(String),
}

/// The service a native family uses to call the Python backend for the caller of the
/// inbound request it is serving, reached through the family context.
pub trait InternalCall: Send + Sync {
    /// Sends `outbound` to the backend with the credential the front door verified on
    /// `inbound`, and nothing else that identifies a caller. The CLI-internal marker and a
    /// runtime grant that the family set on `outbound` are forwarded on purpose.
    fn forward<'a>(
        &'a self,
        inbound: &'a Parts,
        outbound: OutboundRequest,
    ) -> BoxFut<'a, Result<Response<Body>, InternalCallError>>;
}

/// How a family's routes treat a caller confined to one project by a class B cookie. A
/// family declares it through `RouteFamily::browser_scope`; a family that declares none,
/// and a route its scope does not name, refuse that caller.
pub trait BrowserScope: Send + Sync {
    /// The scope of the route `method` and `path` (the decoded path), or `None` when the
    /// family does not serve it to a confined caller.
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope>;
}

/// What a route serves to a confined browser caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectScope {
    /// The route is scoped by the project and session selectors the request carries.
    ProjectSelector,
    /// The route addresses an object of this kind, whose project the family resolves
    /// through [`scoped_get`] or [`scoped_list`] before it serves it.
    Object {
        /// The kind of object the route addresses.
        kind: &'static str,
    },
    /// The route is refused to a confined caller.
    Refuse,
}

/// An object the guard admitted for the request's caller. Only [`scoped_get`] and
/// [`scoped_list`] build one, so a handler that serves `Scoped` values serves only what
/// the guard looked up and admitted.
#[derive(Debug, PartialEq, Eq)]
pub struct Scoped<T>(T);

impl<T> Scoped<T> {
    /// The admitted object.
    pub fn get(&self) -> &T {
        &self.0
    }

    /// The admitted object, by value.
    pub fn into_inner(self) -> T {
        self.0
    }
}

/// The rows a [`scoped_list`] lookup is asked for: a hint the lookup may push down. The
/// guard still filters every row it returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListScope {
    /// Every project's rows.
    All,
    /// This project's rows and the global rows.
    Project(String),
}

/// The object `lookup` resolves, with the project it belongs to (`None` for a global
/// object), admitted for the caller of `parts`. A caller that was not admitted, an expired
/// agent bearer and a runtime grant are refused before `lookup` runs. A confined caller is served an object of its own project or a
/// global one: an object of another project, an unresolved object and a failed lookup all
/// read as missing, so the answer never reveals that an object exists. Every other caller
/// is served what the lookup resolved, a missing object reading as missing and a failed
/// lookup as a 500.
///
/// Which object a name resolves to is the lookup's choice: a family whose Python prefers
/// the project's object over a global one of the same name resolves in that order. A
/// family whose Python never serves a global object resolves none, so `lookup` never
/// returns one.
pub async fn scoped_get<T, F, Fut, E>(parts: &Parts, lookup: F) -> Result<Scoped<T>, Refusal>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Option<(T, Option<String>)>, E>>,
{
    let confined = guarded(parts)?;
    match (lookup().await, confined) {
        (Ok(Some((object, project))), Some(claim)) if visible(project.as_deref(), claim) => {
            Ok(Scoped(object))
        }
        (Ok(Some((object, _))), None) => Ok(Scoped(object)),
        (Err(_), None) => Err(lookup_failed()),
        _ => Err(Refusal::not_found()),
    }
}

/// The rows `lookup` returns for a [`ListScope`], each with the project it belongs to
/// (`None` for a global row), filtered for the caller of `parts`. A caller that was not
/// admitted, an expired agent bearer and a runtime grant are refused before `lookup` runs. A confined caller's lookup is asked for the
/// caller's project; its rows and the global rows are served and every row of another
/// project is dropped. Every other caller's lookup is asked for every project and its rows
/// are served as returned. A failed lookup reads as a 500.
///
/// A family whose Python lists no global rows for a confined caller leaves them out in
/// its own lookup, since the guard serves every global row the lookup returns.
pub async fn scoped_list<T, F, Fut, E>(parts: &Parts, lookup: F) -> Result<Vec<Scoped<T>>, Refusal>
where
    F: FnOnce(ListScope) -> Fut,
    Fut: Future<Output = Result<Vec<(T, Option<String>)>, E>>,
{
    let confined = guarded(parts)?;
    let scope = confined.map_or(ListScope::All, |claim| ListScope::Project(claim.to_owned()));
    let rows = lookup(scope).await.map_err(|_| lookup_failed())?;
    Ok(rows
        .into_iter()
        .filter(|(_, project)| confined.is_none_or(|claim| visible(project.as_deref(), claim)))
        .map(|(object, _)| Scoped(object))
        .collect())
}

/// Whether a confined caller holding `claim` may see an object of `project`: one of its
/// own project, or a global one (`None`).
fn visible(project: Option<&str>, claim: &str) -> bool {
    project.is_none_or(|project| project == claim)
}

/// The project a confined caller of `parts` is held to, `None` for any other caller an
/// object route serves, or the refusal for a caller it never serves: the admission's own
/// refusal, the login guidance for an unauthenticated caller, `capability_expired` for an
/// expired agent bearer and `route_not_permitted` for a runtime grant.
fn guarded(parts: &Parts) -> Result<Option<&str>, Refusal> {
    match of(parts) {
        Admission::Rejected(refusal) => Err(refusal.clone()),
        Admission::Unauthenticated => {
            Err(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
        }
        Admission::Admitted(Caller::BrowserConfined(confinement)) => {
            Ok(Some(confinement.project_id.as_str()))
        }
        Admission::Admitted(
            Caller::ApiKey { .. }
            | Caller::BreakGlass
            | Caller::Browser { .. }
            | Caller::Agent(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. },
        ) => Ok(None),
        // An expired bearer renews only on the runtime handshake; on an object route it is
        // the expired token it is.
        Admission::Admitted(Caller::AgentRenewal(_)) => Err(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("capability_expired"),
        )),
        // A runtime grant reaches only the routes its family binds, and an object route
        // binds none.
        Admission::Admitted(Caller::RuntimeGrant(_)) => Err(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        )),
    }
}

/// The answer to a failed lookup for a caller the guard does not confine.
fn lookup_failed() -> Refusal {
    Refusal {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        code: None,
        message: Cow::Borrowed("Internal Server Error"),
    }
}

/// What an absent admission reads as: a wiring bug, refused rather than served.
static UNAVAILABLE: Admission = Admission::Rejected(Refusal {
    status: StatusCode::SERVICE_UNAVAILABLE,
    code: Some(ADMISSION_UNAVAILABLE),
    message: Cow::Borrowed(REQUEST_REJECTED),
});

/// The codes whose default message is the login guidance, besides no code at all.
const LOGIN_CODES: [&str; 3] = ["missing_auth", "invalid_token", "session_invalid"];

/// The admission attached to `parts`. An absent value reads as a 503
/// `admission_unavailable` refusal.
pub fn of(parts: &Parts) -> &Admission {
    parts.extensions.get::<Admission>().unwrap_or(&UNAVAILABLE)
}

/// The signed operation a request proved, attached by the front door beside an admitted
/// [`Caller::Agent`] only after the signed-request store verified the proof and spent its
/// nonce. The value is Python's `signed_route_operation` (`restart` or `protected-runs`).
/// A family that admits a signed caller reads it with [`signed_operation`]; an agent bearer
/// carries none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignedOperation(pub &'static str);

/// The operation a verified signed request proved, or `None` for any other request.
pub fn signed_operation(parts: &Parts) -> Option<&'static str> {
    parts
        .extensions
        .get::<SignedOperation>()
        .map(|operation| operation.0)
}

impl Admission {
    /// The admitted caller's class, or `None` when the request was not admitted.
    pub fn class(&self) -> Option<CallerClass> {
        match self {
            Self::Admitted(caller) => Some(caller.class()),
            Self::Unauthenticated | Self::Rejected(_) => None,
        }
    }
}

/// The refusal body in Python's key order: `error`, then `code` when there is one.
#[derive(Serialize)]
struct RefusalBody<'a> {
    error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'a str>,
}

/// FastAPI's `HTTPException` body.
#[derive(Serialize)]
struct DetailBody<'a> {
    detail: &'a str,
}

impl Refusal {
    /// A refusal whose message is Python's default for `code`: the login guidance for no
    /// code and for the login codes, and "Request rejected" otherwise.
    pub fn new(status: StatusCode, code: Option<&'static str>) -> Self {
        let message = match code {
            Some(code) if !LOGIN_CODES.contains(&code) => REQUEST_REJECTED,
            _ => LOGIN_GUIDANCE,
        };
        Self {
            status,
            code,
            message: Cow::Borrowed(message),
        }
    }

    /// FastAPI's 404 for an object that is missing, or that the caller may not learn
    /// exists: `{"detail":"Not Found"}`.
    pub fn not_found() -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code: None,
            message: Cow::Borrowed("Not Found"),
        }
    }

    /// The JSON response for this refusal: compact `{"error":..,"code":..}`, or
    /// `{"detail":..}` for a 404 with no code, served as `application/json`, the bytes
    /// Python's `JSONResponse` renders.
    pub fn into_response(self) -> Response<Body> {
        // String fields always serialize, so the fallback is never taken.
        let bytes = if self.status == StatusCode::NOT_FOUND && self.code.is_none() {
            serde_json::to_vec(&DetailBody {
                detail: &self.message,
            })
        } else {
            serde_json::to_vec(&RefusalBody {
                error: &self.message,
                code: self.code,
            })
        }
        .unwrap_or_default();
        let mut response = Response::new(Body::from(bytes));
        *response.status_mut() = self.status;
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        response
    }
}

impl Caller {
    /// The caller's class. The match is exhaustive, so a new variant needs a class.
    pub fn class(&self) -> CallerClass {
        match self {
            Self::ApiKey { .. } => CallerClass::ApiKey,
            Self::BreakGlass => CallerClass::BreakGlass,
            Self::Browser { .. } => CallerClass::Browser,
            Self::BrowserConfined(_) => CallerClass::BrowserConfined,
            Self::Agent(_) => CallerClass::Agent,
            Self::AgentRenewal(_) => CallerClass::AgentRenewal,
            Self::RuntimeGrant(_) => CallerClass::RuntimeGrant,
            Self::Internal { .. } => CallerClass::Internal,
            Self::DaemonOwned { .. } => CallerClass::DaemonOwned,
        }
    }

    /// Daemon-owned execution for `pipeline_execution_id`, inheriting the caller scope of
    /// the verified `launcher` that started it, or none for work no request launched. An
    /// API key or browser launcher binds its user, and an agent launcher binds
    /// `machine_owner_user_id`, the owner the daemon resolved for its machine, which may be
    /// none. Break-glass and internal launchers bind no scope, and a daemon-owned launcher
    /// passes its own on.
    pub fn daemon_owned(
        launcher: Option<&Caller>,
        machine_owner_user_id: Option<String>,
        pipeline_execution_id: Option<String>,
    ) -> Self {
        let launcher = match launcher {
            None => LauncherScope::unbound(),
            Some(Self::BreakGlass) => {
                LauncherScope::unbound_from(crate::mcp::UnboundOrigin::BreakGlass)
            }
            Some(Self::Internal { .. }) => {
                LauncherScope::unbound_from(crate::mcp::UnboundOrigin::Internal)
            }
            Some(Self::ApiKey { user_id, .. } | Self::Browser { user_id }) => {
                LauncherScope::bound(Some(user_id.clone()))
            }
            Some(Self::BrowserConfined(confinement)) => {
                LauncherScope::bound(Some(confinement.user_id.clone()))
            }
            Some(Self::Agent(_) | Self::AgentRenewal(_)) => {
                LauncherScope::bound(machine_owner_user_id)
            }
            // A runtime-grant caller launches as the credential that presented its grant.
            Some(Self::RuntimeGrant(caller)) => match &caller.bearer {
                grant::GrantBearer::Operator { user_id, .. } => {
                    LauncherScope::bound(user_id.clone())
                }
                grant::GrantBearer::BreakGlass => {
                    LauncherScope::unbound_from(crate::mcp::UnboundOrigin::BreakGlass)
                }
                grant::GrantBearer::Agent(_) => LauncherScope::bound(machine_owner_user_id),
            },
            Some(Self::DaemonOwned { launcher, .. }) => launcher.clone(),
        };
        Self::DaemonOwned {
            pipeline_execution_id,
            launcher,
        }
    }
}

#[cfg(test)]
#[path = "admission/tests.rs"]
mod tests;
