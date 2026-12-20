use axum::{
    Extension, Json,
    extract::Request,
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use gobby_core::admission::{self, Admission, Caller, Refusal};
use serde_json::json;

/// The project a confined browser caller is held to, or `None` for every other caller,
/// whose project selector keeps its existing meaning.
pub(crate) fn confined(admission: Option<Extension<Admission>>) -> Option<String> {
    match admission {
        Some(Extension(Admission::Admitted(Caller::BrowserConfined(confinement)))) => {
            Some(confinement.project_id)
        }
        _ => None,
    }
}

/// Python's read permission on the record reads, one named answer per caller class: every
/// browser login and operator credential reads with its selector as sent (the door has
/// already refused a managed browser's foreign selector), and every other class is refused
/// before the handler runs, so a refused read touches no stored state.
pub(crate) async fn admit_read(request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let refusal = match admission::of(&parts) {
        Admission::Admitted(
            Caller::ApiKey { .. }
            | Caller::BreakGlass
            | Caller::Browser { .. }
            | Caller::BrowserConfined(_),
        ) => None,
        Admission::Admitted(
            Caller::Agent(_)
            | Caller::AgentRenewal(_)
            | Caller::RuntimeGrant(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. },
        ) => Some(Refusal::new(StatusCode::FORBIDDEN, None).into_response()),
        Admission::Unauthenticated => Some(
            (
                StatusCode::UNAUTHORIZED,
                Json(json!({"detail": "Authentication required"})),
            )
                .into_response(),
        ),
        Admission::Rejected(refusal) => Some(refusal.clone().into_response()),
    };
    match refusal {
        Some(refusal) => refusal,
        None => next.run(Request::from_parts(parts, body)).await,
    }
}
