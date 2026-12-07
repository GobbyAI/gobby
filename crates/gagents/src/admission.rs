//! The HTTP admission class every `/api/agents` and `/api/source-control` row declares.
//!
//! No such route is in Python's agent capability matrix
//! (`src/gobby/servers/auth_service.py::_AGENT_CAPABILITY_MATRIX`) or grant routes
//! (`src/gobby/servers/grant_auth.py::_GRANT_ROUTES`), so each admits API keys (the
//! bootstrap machine key included), the loopback break-glass operator and browser cookies
//! only. A confined cookie is admitted here: the front door has already refused its
//! mutating methods, and a row narrows its reads to the claimed project through
//! `scoped_list`.

use axum::http::StatusCode;
use axum::http::request::Parts;
use gobby_core::admission::{self, Admission, Caller, Refusal};

/// Admits the request's verified caller under the agents HTTP class, or returns the
/// answer that refuses it: the front door's own refusal, 401 `missing_auth` with no
/// credential, 401 `route_not_permitted` for an agent bearer, renewing or not (Python's
/// answer for a token off its capability matrix), and 403 for a caller no request to
/// these routes produces: a runtime grant (no checkout route binds one), an in-process
/// call or daemon-owned work.
pub fn agent_http_admission_class(parts: &Parts) -> Result<&Caller, Refusal> {
    match admission::of(parts) {
        Admission::Rejected(refusal) => Err(refusal.clone()),
        Admission::Unauthenticated => {
            Err(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")))
        }
        Admission::Admitted(
            caller @ (Caller::ApiKey { .. }
            | Caller::BreakGlass
            | Caller::Browser { .. }
            | Caller::BrowserConfined(_)),
        ) => Ok(caller),
        Admission::Admitted(Caller::Agent(_) | Caller::AgentRenewal(_)) => Err(Refusal::new(
            StatusCode::UNAUTHORIZED,
            Some("route_not_permitted"),
        )),
        Admission::Admitted(
            Caller::RuntimeGrant(_) | Caller::Internal { .. } | Caller::DaemonOwned { .. },
        ) => Err(Refusal::new(StatusCode::FORBIDDEN, None)),
    }
}

#[cfg(test)]
mod tests;
