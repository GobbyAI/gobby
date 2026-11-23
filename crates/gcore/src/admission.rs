//! The verified admission the front door attaches to every natively claimed request.
//!
//! An admission has exactly three outcomes: the caller was admitted with a class, no
//! credential was presented on a path that allows that, or the request is refused. A
//! family reads the per-request value with [`of`]. A missing value is a wiring bug and
//! reads as a refusal, never as an operator, so an unclassified caller fails closed.

use std::borrow::Cow;

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Response, StatusCode};
use serde::Serialize;

/// Python's login guidance, the message for a refusal with no code or with one of the
/// codes `missing_auth`, `invalid_token` and `session_invalid`.
pub const LOGIN_GUIDANCE: &str = "Authentication required. CLI clients need an API key in \
     bootstrap.yaml and gdaemon (run 'gobby auth login'). Browsers: log in.";

/// The message for a refusal whose code carries no login guidance.
pub const REQUEST_REJECTED: &str = "Request rejected";

/// The code an absent admission reads with.
pub const ADMISSION_UNAVAILABLE: &str = "admission_unavailable";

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

/// A refusal, rendered as `{"error": message, "code": code}`.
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
    Operator {
        /// The user the key belongs to.
        user_id: String,
        /// The machine the key was issued to.
        machine_id: String,
        /// The key's id.
        key_id: String,
    },
    /// The loopback break-glass operator.
    LocalOperator,
    /// A `gobby_session` cookie backed by a live `auth_sessions` row.
    Browser {
        /// The signed-in user.
        user_id: String,
    },
    /// A `browser-testing.` cookie confined to one project and run.
    BrowserConfined(Confinement),
    /// A `gobby-agent-v1` bearer of any kind, session tokens included.
    Agent(AgentClaims),
    /// An in-process call a native family makes; never produced from a request.
    Internal {
        /// The family making the call.
        family: &'static str,
        /// The caller the family acts for, if any.
        on_behalf: Option<Box<Caller>>,
    },
    /// Execution the daemon owns, with no principal; never produced from a request.
    DaemonOwned {
        /// The pipeline execution the work belongs to, if any.
        pipeline_execution_id: Option<String>,
    },
}

/// The class of a [`Caller`], one per variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CallerClass {
    /// [`Caller::Operator`].
    Operator,
    /// [`Caller::LocalOperator`].
    LocalOperator,
    /// [`Caller::Browser`].
    Browser,
    /// [`Caller::BrowserConfined`].
    BrowserConfined,
    /// [`Caller::Agent`].
    Agent,
    /// [`Caller::Internal`].
    Internal,
    /// [`Caller::DaemonOwned`].
    DaemonOwned,
}

/// What a confined browser-testing cookie is bound to.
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

    /// The JSON response for this refusal: compact `{"error":..,"code":..}` served as
    /// `application/json`, the bytes Python's `JSONResponse` renders.
    pub fn into_response(self) -> Response<Body> {
        let body = RefusalBody {
            error: &self.message,
            code: self.code,
        };
        // Two string fields always serialize, so the fallback is never taken.
        let bytes = serde_json::to_vec(&body).unwrap_or_default();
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
            Self::Operator { .. } => CallerClass::Operator,
            Self::LocalOperator => CallerClass::LocalOperator,
            Self::Browser { .. } => CallerClass::Browser,
            Self::BrowserConfined(_) => CallerClass::BrowserConfined,
            Self::Agent(_) => CallerClass::Agent,
            Self::Internal { .. } => CallerClass::Internal,
            Self::DaemonOwned { .. } => CallerClass::DaemonOwned,
        }
    }
}

#[cfg(test)]
#[path = "admission/tests.rs"]
mod tests;
