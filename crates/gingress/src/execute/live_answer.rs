//! The live answer, and what it alone holds: the session credential and the notice's line. Both
//! are added after the record, so no replay and no file holds either.

use axum::body::Body;
use axum::http::{Response, StatusCode};
use gobby_core::session_credential::{SESSION_CREDENTIAL_FIELD, SessionCredential};
use serde_json::{Map, Value, json};

use super::Pending;
use crate::adapter_execution::AnswerNotice;
use crate::hook_responses as answer;

/// The field every CLI shows its user.
const SYSTEM_MESSAGE: &str = "systemMessage";

/// Records `response` as the envelope's terminal answer and returns it with what only the caller
/// gets (session_claim.py `attach_session_credential`).
pub(super) async fn processed(
    pending: &mut Pending,
    response: Map<String, Value>,
    credential: Option<&SessionCredential>,
    notice: Option<&AnswerNotice>,
) -> Response<Body> {
    let mut body = Value::Object(response);
    pending.finalize(&body).await;
    if let Some(minted) = credential {
        body[SESSION_CREDENTIAL_FIELD] = json!({
            "token": minted.token,
            "session_id": minted.session_id,
            "project_id": minted.project_id,
        });
    }
    if let Some(AnswerNotice(notice)) = notice {
        let line = notice.line();
        body[SYSTEM_MESSAGE] = match body[SYSTEM_MESSAGE].as_str() {
            Some(message) if !message.is_empty() => format!("{message}\n{line}").into(),
            _ => line.into(),
        };
        notice.sent();
    }
    answer::json(StatusCode::OK, &body)
}
