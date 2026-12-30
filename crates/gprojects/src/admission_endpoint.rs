//! The hub's answer to `POST /api/nodes/admission`: whether a node's credential admits one
//! node-local operation on one project.
//!
//! The caller must be a node's own API key, which the front door has already admitted. The
//! question names the credential by its SHA-256 and the operation by its table id. The hub
//! looks the credential up through the hub authority and answers with the node checker's
//! reply: an admitted result the node verifies, or a refusal that names the node's machine.
//! Every other outcome is the refusal the node passes through.

use std::borrow::Cow;

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, Method, Request, Response, StatusCode};
use gobby_core::admission::{
    ADMISSION_UNAVAILABLE, Admission, BROWSER_PROJECT_MISMATCH, Caller, ClassBLookup,
    NODE_ADMISSION_PATH, NodeAdmissionAuthority, NodeAdmissionRequest, NodeCredentialKind, Refusal,
    browser_route_allowed, of,
};
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};
use serde_json::{Value, json};

use crate::node_admission::{Access, NodeOperation, operation};
use crate::services::ProjectServices;

/// The largest question the endpoint reads. A question is a few hundred bytes.
pub const BODY_LIMIT: usize = 16 * 1024;

/// The one row the family claims: `POST /api/nodes/admission`, answered after the refusal
/// gate and the credential check.
pub const CLAIMS: &[RouteClaim] = &[RouteClaim {
    method: Some(Method::POST),
    path: PathMatch::Exact(NODE_ADMISSION_PATH),
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

/// What the hub decided for a question that reached a lookup.
enum Decision {
    /// The credential is not admitted.
    Refused,
    /// The credential is admitted for this class, user and session.
    Admitted {
        class: &'static str,
        user_id: String,
        session_id: Option<String>,
    },
}

/// Answers the claimed request. The caller and the authority are checked before the body is
/// read, and the body is read before any lookup. Every outcome is an answer: a refusal of
/// the caller, the question or the lookup, or the hub's reply.
pub async fn serve(services: Option<&ProjectServices>, request: Request<Body>) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let node = match of(&parts) {
        Admission::Admitted(Caller::ApiKey { machine_id, .. }) => machine_id.clone(),
        Admission::Admitted(_) => return refusal(node_credential_required()),
        Admission::Unauthenticated => {
            return refusal(Refusal::new(StatusCode::UNAUTHORIZED, Some("missing_auth")));
        }
        Admission::Rejected(refused) => return refusal(refused.clone()),
    };
    // The hub's own machine is read from the home, so the refusal of the hub's key does not
    // wait for an authority. A home that does not name the hub's machine answers unavailable.
    let Some(hub) = services.and_then(ProjectServices::hub_machine_id) else {
        return refusal(unavailable());
    };
    if hub == node {
        return refusal(node_credential_required());
    }
    let Some(authority) = services.and_then(ProjectServices::node_admission) else {
        return refusal(unavailable());
    };
    let (question, op) = match read_question(body).await {
        Ok(read) => read,
        Err(error) => return refusal(error),
    };
    let decision = match decide(authority.as_ref(), &question, op).await {
        Ok(decision) => decision,
        Err(error) => return refusal(error),
    };
    let checkout = if matches!(&decision, Decision::Admitted { .. })
        && crate::node_admission::checkout_read(op.path).is_some()
    {
        match checkout_binding(services, &question.project_id, &node).await {
            Ok(checkout) => checkout,
            Err(error) => return refusal(error),
        }
    } else {
        None
    };
    json_reply(&node, &question.project_id, decision, checkout)
}

async fn checkout_binding(
    services: Option<&ProjectServices>,
    project: &str,
    machine: &str,
) -> Result<Option<gobby_core::admission::NodeCheckoutBinding>, Refusal> {
    let Some(services) = services else {
        return Ok(None);
    };
    let Some(pool) = services.serve_pool() else {
        return Ok(None);
    };
    let (project, machine) = (
        uuid::Uuid::parse_str(project),
        uuid::Uuid::parse_str(machine),
    );
    let (Ok(project), Ok(machine)) = (project, machine) else {
        return Ok(None);
    };
    let root = crate::checkout_files::registered(pool, project, Some(machine), true)
        .await
        .map_err(|_| unavailable())?
        .flatten();
    let config = services.config_epoch();
    let key = gobby_core::admission::CHECKOUT_MARKER_LIMIT_KEY;
    let marker_max_bytes = config
        .active_values
        .get(key)
        .filter(|value| Some(*value) != gobby_core::config::exact_key_default(key))
        .map(|value| gobby_core::admission::checkout_marker_limit(value).ok_or_else(unavailable))
        .transpose()?;
    Ok(
        root.map(|root_path| gobby_core::admission::NodeCheckoutBinding {
            root_path: root_path.into(),
            marker_max_bytes,
        }),
    )
}

/// Reads the question from the body: at most the cap, a JSON object with exactly the
/// request's fields, and an operation the table holds.
async fn read_question(
    body: Body,
) -> Result<(NodeAdmissionRequest, &'static NodeOperation), Refusal> {
    // The read stops at the cap, so a failed read is a body past it or a broken connection.
    let bytes = axum::body::to_bytes(body, BODY_LIMIT)
        .await
        .map_err(|_| Refusal::new(StatusCode::PAYLOAD_TOO_LARGE, Some("payload_too_large")))?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid_request())?;
    let question: NodeAdmissionRequest = serde_json::from_value(value).map_err(|error| {
        if error.to_string().contains("unknown field") {
            Refusal::new(StatusCode::BAD_REQUEST, Some("unknown_field"))
        } else {
            invalid_request()
        }
    })?;
    let op = operation(&question.operation)
        .ok_or_else(|| Refusal::new(StatusCode::BAD_REQUEST, Some("unknown_operation")))?;
    Ok((question, op))
}

/// The hub's decision for one question. Each credential kind has its own lookup, and each
/// admitted result names the project the question asked about.
async fn decide(
    authority: &dyn NodeAdmissionAuthority,
    question: &NodeAdmissionRequest,
    op: &NodeOperation,
) -> Result<Decision, Refusal> {
    let sha256 = question.credential.sha256.as_str();
    match question.credential.kind {
        NodeCredentialKind::ApiKey => {
            let identity = authority
                .resolve_api_key(sha256)
                .await
                .map_err(|_| key_resolver_unavailable())?;
            let Some(identity) = identity else {
                return Ok(Decision::Refused);
            };
            project_live(authority, &question.project_id).await?;
            Ok(Decision::Admitted {
                class: "operator",
                user_id: identity.user_id,
                session_id: None,
            })
        }
        NodeCredentialKind::SessionCookie => {
            let user = authority
                .class_a_session(sha256)
                .await
                .map_err(|_| unavailable())?;
            let Some(user_id) = user else {
                return Ok(Decision::Refused);
            };
            project_live(authority, &question.project_id).await?;
            Ok(Decision::Admitted {
                class: "browser",
                user_id,
                session_id: None,
            })
        }
        NodeCredentialKind::BrowserTestingCookie => match authority.class_b(sha256).await {
            ClassBLookup::OwnerPython => Err(Refusal::new(
                StatusCode::SERVICE_UNAVAILABLE,
                Some("owner_python"),
            )),
            ClassBLookup::NotLive => Ok(Decision::Refused),
            ClassBLookup::Live {
                user_id,
                project_id,
                session_id,
            } => {
                let method: Method = op.method.parse().map_err(|_| unavailable())?;
                if op.access != Access::Read || !browser_route_allowed(&method, op.path) {
                    return Err(Refusal::new(
                        StatusCode::FORBIDDEN,
                        Some("browser_authority_refused"),
                    ));
                }
                if project_id != question.project_id {
                    return Err(Refusal {
                        status: StatusCode::FORBIDDEN,
                        code: None,
                        message: Cow::Borrowed(BROWSER_PROJECT_MISMATCH),
                    });
                }
                Ok(Decision::Admitted {
                    class: "browser_testing",
                    user_id,
                    session_id: Some(session_id),
                })
            }
        },
    }
}

/// The project must be live. A project the hub does not hold is a 404; a lookup that
/// cannot be made is unavailable.
async fn project_live(
    authority: &dyn NodeAdmissionAuthority,
    project_id: &str,
) -> Result<(), Refusal> {
    match authority.project_live(project_id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(Refusal::new(
            StatusCode::NOT_FOUND,
            Some("project_not_found"),
        )),
        Err(_) => Err(unavailable()),
    }
}

/// The hub's reply for a decision, naming the node's own machine.
fn json_reply(
    node: &str,
    project_id: &str,
    decision: Decision,
    checkout: Option<gobby_core::admission::NodeCheckoutBinding>,
) -> Response<Body> {
    let mut body = match decision {
        Decision::Refused => json!({"admitted": false, "machine_id": node}),
        Decision::Admitted {
            class,
            user_id,
            session_id,
        } => json!({
            "admitted": true,
            "class": class,
            "user_id": user_id,
            "project_id": project_id,
            "session_id": session_id,
            "machine_id": node,
        }),
    };
    if let Some(checkout) = checkout {
        body["checkout"] = json!(checkout);
    }
    let mut response = Response::new(Body::from(body.to_string()));
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}

/// A refusal as the response the front door answers with.
fn refusal(refused: Refusal) -> Response<Body> {
    refused.into_response()
}

fn node_credential_required() -> Refusal {
    Refusal::new(StatusCode::FORBIDDEN, Some("node_credential_required"))
}

fn invalid_request() -> Refusal {
    Refusal::new(StatusCode::BAD_REQUEST, Some("invalid_request"))
}

fn unavailable() -> Refusal {
    Refusal::new(StatusCode::SERVICE_UNAVAILABLE, Some(ADMISSION_UNAVAILABLE))
}

/// The refusal when the key resolver cannot answer, which the outer resolver names the same way.
fn key_resolver_unavailable() -> Refusal {
    Refusal::new(
        StatusCode::SERVICE_UNAVAILABLE,
        Some("key_resolver_unavailable"),
    )
}
