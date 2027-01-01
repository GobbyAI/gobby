//! `GET /api/auth/status` and `POST /api/auth/logout`: whether a request carries accepted
//! credentials, and closing the auth session its `gobby_session` cookie names.
//!
//! A port of `auth_status` and `logout` (`src/gobby/servers/routes/auth.py:181-198`). The
//! front door answers nothing on these public paths, so status resolves the request's
//! credentials itself in Python's order (`AuthService.authenticate` and `_legacy_rejection`,
//! `src/gobby/servers/auth_service.py:296-331`, `:461-480`). Logout reads the cookie alone.
//!
//! Neither route catches a database error: Python's global handler answers it
//! (`src/gobby/servers/exception_handlers.py:74-145`), 503 for a hub pool outage and 500 for
//! anything else, with no cookie set. With no hub database at all a cookie's lookup is status's
//! 500 and logout's 503 `Database not available` (`src/gobby/servers/routes/auth.py:93-95`).

use std::io::ErrorKind;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context as _;
use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Response, StatusCode};
use deadpool_postgres::tokio_postgres;
use gobby_core::postgres_pool::{Pool, PoolError, TransactionError};
use time::OffsetDateTime;

use super::keys::no_database;
use super::sessions::AuthSessions;
use crate::front_door::admission::browser::BrowserTestingRegistry;
use crate::front_door::admission::cookie::{
    BROWSER_COOKIE_PREFIX, SESSION_COOKIE, bearer_token, session_cookie,
};
use crate::front_door::admission::local::{
    BreakGlassRequest, break_glass_admits, presents_machine_bearer, presents_session_selector,
};

pub(super) const STATUS_PATH: &str = "/api/auth/status";
pub(super) const LOGOUT_PATH: &str = "/api/auth/logout";

/// Status's answers (`src/gobby/servers/routes/auth.py:194-198`).
const AUTHENTICATED_BODY: &str = r#"{"authenticated":true}"#;
const UNAUTHENTICATED_BODY: &str = r#"{"authenticated":false}"#;
/// Logout's answer (`src/gobby/servers/routes/auth.py:190`).
const LOGGED_OUT_BODY: &str = r#"{"ok":true}"#;
/// The global handler's pool-outage 503 (`src/gobby/servers/exception_handlers.py:107-119`).
const HUB_UNAVAILABLE_BODY: &str = r#"{"status":"error","message":"Hub temporarily unavailable"}"#;
/// The global handler's 500 for any other error (`src/gobby/servers/exception_handlers.py:121-145`).
const INTERNAL_ERROR_BODY: &str =
    r#"{"status":"error","message":"Internal server error","error_logged":true}"#;

/// `email.utils.format_datetime(..., usegmt=True)`, the IMF-fixdate Starlette writes.
const IMF_FIXDATE: &str =
    "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT";

/// What status reads from one request besides its headers.
pub struct StatusRequest<'a> {
    /// The request headers, as the front door passes them on.
    pub headers: &'a HeaderMap,
    /// The socket peer the front door observed.
    pub peer: Option<IpAddr>,
    /// Whether the front door resolved a stamped API key for this request.
    pub stamped: bool,
    /// Whether the front door admitted this request's class B cookie.
    pub class_b: bool,
}

/// Status and logout over the hub's `auth_sessions`, with the break-glass credential home and
/// the bootstrap file that holds the machine key.
pub struct StatusRoutes {
    sessions: Option<AuthSessions>,
    credential_home: Option<PathBuf>,
    bootstrap_path: PathBuf,
}

impl StatusRoutes {
    /// Status and logout over `pool`, or with no hub database when `pool` is `None`, reading
    /// break-glass from `credential_home` and the machine key from the bootstrap file at
    /// `bootstrap_path`.
    pub fn new(
        pool: Option<Arc<Pool>>,
        credential_home: Option<PathBuf>,
        bootstrap_path: PathBuf,
    ) -> Self {
        Self {
            sessions: pool.map(AuthSessions::new),
            credential_home,
            bootstrap_path,
        }
    }

    /// Answer one `GET /api/auth/status`: 200 `{"authenticated": <bool>}`, or the global
    /// handler's answer when the cookie lookup fails.
    pub async fn status(&self, request: StatusRequest<'_>) -> Response<Body> {
        match self.authenticated(&request).await {
            Ok(true) => json_response(StatusCode::OK, AUTHENTICATED_BODY),
            Ok(false) => json_response(StatusCode::OK, UNAUTHENTICATED_BODY),
            Err(error) => global_handler_answer("GET", STATUS_PATH, &error),
        }
    }

    /// Answer one `POST /api/auth/logout`: end the class B session and delete the row a truthy
    /// `gobby_session` cookie names, whatever its expiry, then 200 `{"ok": true}` clearing the
    /// cookie. Every other credential is ignored (`src/gobby/servers/routes/auth.py:181-192`).
    /// `registry` holds this process's class B sessions, when it owns any. Its session ends
    /// before the store is read, so it ends even when the row cannot be deleted.
    pub async fn logout(
        &self,
        headers: &HeaderMap,
        registry: Option<&BrowserTestingRegistry>,
    ) -> Response<Body> {
        if let Some(token) = session_cookie(headers).filter(|token| !token.is_empty()) {
            if let Some(registry) = registry {
                registry.revoke(&token);
            }
            let Some(sessions) = &self.sessions else {
                return no_database();
            };
            if let Err(error) = sessions.delete(&token).await {
                return global_handler_answer("POST", LOGOUT_PATH, &error);
            }
        }
        let mut response = json_response(StatusCode::OK, LOGGED_OUT_BODY);
        if let Ok(value) = HeaderValue::from_str(&cleared_cookie(OffsetDateTime::now_utc())) {
            response.headers_mut().insert(SET_COOKIE, value);
        }
        response
    }

    /// `AuthService.is_request_authenticated` in `authenticate`'s order
    /// (`src/gobby/servers/auth_service.py:296-331`, `:461-480`).
    async fn authenticated(&self, request: &StatusRequest<'_>) -> anyhow::Result<bool> {
        let headers = request.headers;
        let cookie = session_cookie(headers);
        // A class B cookie is decided before anything else (`:297-316`), and the front door has
        // decided it: one it did not admit is `session_invalid`, without a query.
        if cookie
            .as_deref()
            .is_some_and(|token| token.starts_with(BROWSER_COOKIE_PREFIX))
        {
            return Ok(request.class_b);
        }
        let break_glass = self.credential_home.as_deref().is_some_and(|home| {
            break_glass_admits(
                home,
                &BreakGlassRequest {
                    peer: request.peer,
                    websocket: false,
                    headers,
                },
            )
        });
        // `_machine_bearer_selects_session` (`:324-331`, `:537-552`): a session selector
        // beside a credential that names no session is refused.
        if presents_session_selector(headers)
            && (break_glass
                || request.stamped
                || presents_machine_bearer(&self.bootstrap_path, headers).await)
        {
            return Ok(false);
        }
        // `_legacy_rejection` (`:461-480`).
        if break_glass || request.stamped {
            return Ok(true);
        }
        // A bearer-scheme `Authorization` decides before the cookie. A bare `Bearer` is
        // `missing_auth`; any other token is refused, because no capability may read status
        // (`_classify_agent_token`, `:652-672`), and an unstamped key is no key.
        if bearer_token(headers).is_some() {
            return Ok(false);
        }
        // `validate_session` refuses an empty token before it names the database (`:731-737`).
        match cookie.filter(|token| !token.is_empty()) {
            Some(token) => {
                self.sessions
                    .as_ref()
                    .context("no hub database is configured")?
                    .validate(&token)
                    .await
            }
            None => Ok(false),
        }
    }
}

/// Starlette's `delete_cookie(key=COOKIE_NAME, path="/")` line at `now`: an empty quoted
/// value, `expires` now as an IMF-fixdate, `Max-Age=0`, `Path=/`, `SameSite=lax`, in
/// `Morsel`'s sorted attribute order.
fn cleared_cookie(now: OffsetDateTime) -> String {
    let date = time::format_description::parse(IMF_FIXDATE)
        .ok()
        .and_then(|format| now.format(&format).ok())
        .unwrap_or_default();
    format!("{SESSION_COOKIE}=\"\"; expires={date}; Max-Age=0; Path=/; SameSite=lax")
}

/// Python's global handler answer for an uncaught error on `method path`.
pub(crate) fn global_handler_answer(
    method: &str,
    path: &str,
    error: &anyhow::Error,
) -> Response<Body> {
    if log_uncaught(method, path, error) {
        json_response(StatusCode::SERVICE_UNAVAILABLE, HUB_UNAVAILABLE_BODY)
    } else {
        json_response(StatusCode::INTERNAL_SERVER_ERROR, INTERNAL_ERROR_BODY)
    }
}

/// Log an uncaught error on `method path` as Python's global handler does: a warning for a hub
/// pool outage, an error record for anything else
/// (`src/gobby/servers/exception_handlers.py:107-132`). Says whether it was an outage.
pub(super) fn log_uncaught(method: &str, path: &str, error: &anyhow::Error) -> bool {
    let outage = pool_unavailable(error);
    let error_class = error
        .chain()
        .find_map(|cause| {
            if let Some(error) = cause.downcast_ref::<TransactionError>() {
                Some(error.log_class())
            } else if cause.is::<PoolError>() {
                Some("pool")
            } else if cause.is::<tokio_postgres::Error>() {
                Some("database")
            } else {
                None
            }
        })
        .unwrap_or("internal");
    if outage {
        tracing::warn!(
            method,
            path,
            error_class,
            "Hub temporarily unavailable for HTTP request"
        );
    } else {
        tracing::error!(
            method,
            path,
            error_class,
            "Unhandled exception in HTTP server"
        );
    }
    outage
}

/// `is_pool_unavailable` (`src/gobby/storage/hub/postgres_pool.py:114-142`) over the error
/// chain: a checkout that gave no connection, or a driver error that is an outage. Everything
/// else, a missing table or a closed pool included, is not one.
///
/// Python's pool retries a failed connection until the checkout raises `PoolTimeout`. The native
/// pool names a hub it cannot reach and a session without the runtime role instead, so those are
/// Python's `PoolTimeout` too. Its `PoolClosed` is not.
pub(crate) fn pool_unavailable(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        // The transparent transaction wrapper skips the pool error in its source chain.
        let pool = cause.downcast_ref::<PoolError>().or_else(|| {
            match cause.downcast_ref::<TransactionError>() {
                Some(TransactionError::Pool(pool)) => Some(pool),
                _ => None,
            }
        });
        if let Some(pool) = pool {
            return matches!(
                pool,
                PoolError::Unavailable { .. }
                    | PoolError::RuntimeRoleUnavailable { .. }
                    | PoolError::AcquireTimeout
            );
        }
        cause
            .downcast_ref::<tokio_postgres::Error>()
            .is_some_and(driver_outage)
    })
}

/// `_POOL_UNAVAILABLE_MESSAGE_MARKERS` (`src/gobby/storage/hub/postgres_pool.py:95-107`).
const OUTAGE_MARKERS: [&str; 11] = [
    "couldn't get a connection",
    "terminating connection",
    "connection is closed",
    "connection not open",
    "server closed the connection unexpectedly",
    "ssl syscall error",
    "could not receive data from server",
    "could not send data to server",
    "connection refused",
    "connection timed out",
    "no connection to the server",
];

/// With a SQLSTATE the code alone decides: a connection, transaction-rollback, resource or
/// shutdown class. Without one an outage marker does.
fn driver_outage(error: &tokio_postgres::Error) -> bool {
    match error.code() {
        Some(state) => {
            let code = state.code();
            ["08", "40", "53"]
                .iter()
                .any(|class| code.starts_with(class))
                || matches!(code, "57P01" | "57P02" | "57P03" | "57P05")
        }
        None => psycopg_text(error).is_some_and(|text| {
            let text = text.to_lowercase();
            OUTAGE_MARKERS.iter().any(|marker| text.contains(marker))
        }),
    }
}

/// What psycopg's `OperationalError` says where the driver reports `error`, which has no
/// SQLSTATE. The driver words its failures differently, so its own text would match no marker for
/// a lost connection. `None` where psycopg raises something else, whose message Python never
/// reads: an answer that breaks the protocol, or a value that cannot be encoded or decoded.
pub(crate) fn psycopg_text(error: &tokio_postgres::Error) -> Option<String> {
    if error.is_closed() {
        return Some("the connection is closed".to_owned());
    }
    let cause = std::error::Error::source(error)?.downcast_ref::<std::io::Error>()?;
    // The driver keeps its error kind private, and parse and encode failures have an I/O source
    // too, so the kind is read from the fixed text each one displays.
    match error.to_string().as_str() {
        "error connecting to server" => Some(cause.to_string()),
        // The codec refused a message header: libpq's `lost synchronization with server`.
        "error communicating with the server" if cause.kind() == ErrorKind::InvalidData => None,
        "error communicating with the server" => {
            Some(format!("could not receive data from server: {cause}"))
        }
        _ => None,
    }
}

fn json_response(status: StatusCode, body: &'static str) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
