use axum::{
    Json,
    extract::Request,
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Response},
};
use gobby_core::admission::{self, Admission, Caller, Refusal};
use serde_json::json;

/// Python's read permission on the reads its agent capability matrix lists (graph counts
/// and rebuild status): an agent reads as an operator does, and every other class meets
/// `admit_read`.
pub(crate) async fn admit_agent_read(request: Request, next: Next) -> Response {
    if matches!(
        request.extensions().get::<Admission>(),
        Some(Admission::Admitted(Caller::Agent(_)))
    ) {
        return next.run(request).await;
    }
    admit_read(request, next).await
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
