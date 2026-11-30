//! The node-admission contract `POST /api/nodes/admission` carries between a node and the
//! hub: the question a node asks for one credential and one node-local operation, the
//! hub's scoped answer, and the transport a node sends the question through.
//!
//! The answer carries no file content and no identity the hub did not derive from the
//! verified credential. Both sides of the contract use these types.

use axum::body::Bytes;
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::route_family::BoxFut;

/// The kind of credential a node asks the hub to check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeCredentialKind {
    /// A hub-issued API key.
    ApiKey,
    /// A class A `gobby_session` cookie.
    SessionCookie,
    /// A class B browser-testing cookie.
    BrowserTestingCookie,
}

/// The credential a node asks the hub to check: its kind and the SHA-256 of its value.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeCredential {
    /// The kind of credential.
    pub kind: NodeCredentialKind,
    /// The hex SHA-256 of the credential's value. The value itself never travels.
    pub sha256: String,
}

/// The question a node asks the hub: whether `credential` admits `operation` on
/// `project_id`. Any other field is refused, so a request cannot name a machine, a
/// session, or a method or path of its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeAdmissionRequest {
    /// The credential to check.
    pub credential: NodeCredential,
    /// The id of a node-local operation.
    pub operation: String,
    /// The project the operation would act on.
    pub project_id: String,
}

/// An admitted check's result. The hub derives every field from the verified credential,
/// and the node checks `machine_id` and `project_id` before any local I/O.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeAdmitted {
    /// The caller's class.
    pub class: String,
    /// The user the credential belongs to, or `None` when it belongs to no user.
    pub user_id: Option<String>,
    /// The project the credential was checked for.
    pub project_id: String,
    /// The session the credential is bound to, or `None` when it is not bound.
    pub session_id: Option<String>,
    /// The machine the hub names. It must be the node's own.
    pub machine_id: String,
}

/// The hub's answer, decoded and validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeAdmissionReply {
    /// The credential is not admitted. The body's other fields are ignored.
    Refused,
    /// The credential is admitted with this result.
    Admitted(NodeAdmitted),
}

impl NodeAdmissionReply {
    /// Decodes a hub body as raw JSON, then validates it. With `admitted` false the body
    /// is a refusal, whatever else it holds. With `admitted` true it must hold exactly
    /// the five result fields, each of its type, and nothing else. Any other body, one
    /// with no boolean `admitted` included, is malformed, so `None`.
    pub fn decode(body: &[u8]) -> Option<Self> {
        let Value::Object(mut fields) = serde_json::from_slice::<Value>(body).ok()? else {
            return None;
        };
        match fields.remove("admitted")? {
            Value::Bool(false) => Some(Self::Refused),
            Value::Bool(true) => admitted_fields(fields).map(Self::Admitted),
            _ => None,
        }
    }
}

/// The result fields of an admitted body, which must be the only fields it holds.
fn admitted_fields(mut fields: Map<String, Value>) -> Option<NodeAdmitted> {
    let class = take_text(&mut fields, "class")?;
    let user_id = take_nullable_text(&mut fields, "user_id")?;
    let project_id = take_text(&mut fields, "project_id")?;
    let session_id = take_nullable_text(&mut fields, "session_id")?;
    let machine_id = take_text(&mut fields, "machine_id")?;
    fields.is_empty().then_some(NodeAdmitted {
        class,
        user_id,
        project_id,
        session_id,
        machine_id,
    })
}

/// A required string field, removed from `fields`.
fn take_text(fields: &mut Map<String, Value>, key: &str) -> Option<String> {
    match fields.remove(key)? {
        Value::String(text) => Some(text),
        _ => None,
    }
}

/// A required field that is a string or null, removed from `fields`. The outer `Option`
/// is the field's presence; the inner one is its value.
fn take_nullable_text(fields: &mut Map<String, Value>, key: &str) -> Option<Option<String>> {
    match fields.remove(key)? {
        Value::String(text) => Some(Some(text)),
        Value::Null => Some(None),
        _ => None,
    }
}

/// Why a node got no answer from the hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeTransportError {
    /// The hub could not be reached.
    Unavailable,
    /// The hub did not answer in time.
    Timeout,
    /// Any other failure to send the request or read the answer.
    Other(String),
}

/// The path a node sends its [`NodeAdmissionRequest`]s to the hub on, under the node's
/// own authenticated hub credential. It returns the hub's status and body unchanged.
pub trait NodeAdmissionTransport: Send + Sync {
    /// Sends `request` to the hub and returns the status and body the hub answered.
    fn admit<'a>(
        &'a self,
        request: &'a NodeAdmissionRequest,
    ) -> BoxFut<'a, Result<(StatusCode, Bytes), NodeTransportError>>;
}
