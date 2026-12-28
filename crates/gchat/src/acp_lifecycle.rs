//! Dormant HTTP lifecycle for persisted ACP-backed web-chat sessions.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{HeaderValue, Request, Response, StatusCode, header::CONTENT_TYPE};
use gobby_core::admission;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};

use crate::session_create::admit;

mod native;
pub use native::{AcpLifecyclePolicy, NativeAcpLifecycle};
mod storage;

pub const CLOSE_PATH: &str = "/api/sessions/{session_id}/acp/close";
pub const DELETE_PATH: &str = "/api/sessions/{session_id}/acp/delete";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Close,
    Delete,
}

impl Operation {
    fn method(self) -> &'static str {
        match self {
            Self::Close => "session/close",
            Self::Delete => "session/delete",
        }
    }
}

/// Durable row identity and its Sessions wire projection, including ACP metadata.
#[derive(Clone)]
pub struct AcpSession {
    pub id: String,
    pub project_id: String,
    pub source: String,
    pub session_type: String,
    pub external_id: String,
    pub workspace_path: Option<PathBuf>,
    pub workspace_generation: i32,
    pub sandbox_enabled: bool,
    pub sandbox_policy_hash: Option<String>,
    pub wire: Map<String, Value>,
}

/// Absolute real paths resolved from the saved workspace and the owning project's registered roots.
pub struct WorkspacePaths {
    pub workspace: PathBuf,
    pub registered_roots: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    Expired(Map<String, Value>),
    Missing,
}

#[derive(Clone, Debug)]
pub enum LifecycleError {
    SessionNotFound(String),
    InvalidTarget(String),
    ProviderUnavailable(String),
    WorkspaceIdentity(String),
    CapabilityUnsupported,
    Internal,
}

impl LifecycleError {
    fn into_response(self, operation: Operation) -> Response<Body> {
        let (status, message) = match self {
            Self::SessionNotFound(id) => (StatusCode::NOT_FOUND, id),
            Self::InvalidTarget(id) => (StatusCode::BAD_REQUEST, id),
            Self::ProviderUnavailable(provider) => (StatusCode::SERVICE_UNAVAILABLE, provider),
            Self::WorkspaceIdentity(message) => (StatusCode::CONFLICT, message),
            Self::CapabilityUnsupported => (
                StatusCode::CONFLICT,
                format!("ACP agent does not support {}", operation.method()),
            ),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".into(),
            ),
        };
        json_response(status, json!({"detail": message}))
    }
}

pub trait AcpLifecycleHost: Send + Sync {
    fn perform<'a>(
        &'a self,
        id: &'a str,
        operation: Operation,
    ) -> BoxFut<'a, Result<Value, LifecycleError>>
    where
        Self: Sized,
    {
        Box::pin(apply(self, id, operation))
    }

    fn lookup<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<AcpSession>, LifecycleError>>;
    fn is_acp_provider(&self, source: &str) -> bool;
    fn check_provider(&self, source: &str) -> Result<(), LifecycleError>;
    fn workspace_paths<'a>(
        &'a self,
        project_id: &'a str,
        workspace: &'a Path,
    ) -> BoxFut<'a, Result<WorkspacePaths, LifecycleError>>;
    fn check_sandbox_policy(&self, session: &AcpSession) -> Result<(), LifecycleError>;
    /// The operation owner rechecks workspace generation during client startup and verifies
    /// the client's advertised capability before sending the RPC for the saved external ID.
    /// The optional ACP projection comes from the provider used for this operation.
    fn invoke<'a>(
        &'a self,
        operation: Operation,
        session: &'a AcpSession,
    ) -> BoxFut<'a, Result<Option<Value>, LifecycleError>>;
    /// Use the canonical expiry transition, including its existing event publication.
    fn expire<'a>(
        &'a self,
        session: &'a AcpSession,
    ) -> BoxFut<'a, Result<Option<AcpSession>, LifecycleError>>;
    /// Delete or expire a referenced session in one transaction. `Expired` contains the
    /// wire row read after expiry in that transaction.
    fn delete<'a>(
        &'a self,
        session: &'a AcpSession,
    ) -> BoxFut<'a, Result<DeleteOutcome, LifecycleError>>;
}

/// The front door supplies the matched operation and decoded durable session ID.
pub struct AcpLifecycleRoute<H> {
    host: Option<H>,
}

impl<H: AcpLifecycleHost> AcpLifecycleRoute<H> {
    pub fn new(host: Option<H>) -> Self {
        Self { host }
    }

    pub async fn serve(
        &self,
        request: Request<Body>,
        id: &str,
        operation: Operation,
    ) -> Response<Body> {
        let (parts, _) = request.into_parts();
        if let Err(refusal) = admit(admission::of(&parts)) {
            return refusal.into_response();
        }
        let Some(host) = &self.host else {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"detail": "Session manager not available"}),
            );
        };
        match host.perform(id, operation).await {
            Ok(body) => json_response(StatusCode::OK, body),
            Err(error) => error.into_response(operation),
        }
    }
}

async fn apply(
    host: &impl AcpLifecycleHost,
    id: &str,
    operation: Operation,
) -> Result<Value, LifecycleError> {
    let session = host
        .lookup(id)
        .await?
        .ok_or_else(|| LifecycleError::SessionNotFound(id.into()))?;
    if session.session_type != "web_chat"
        || !host.is_acp_provider(&session.source)
        || session.external_id.is_empty()
    {
        return Err(LifecycleError::InvalidTarget(session.id));
    }

    check_identity(host, &session).await?;
    let acp = host.invoke(operation, &session).await?;
    let (mut wire, disposition) = match operation {
        Operation::Close => (expire(host, session).await?, None),
        Operation::Delete => match host.delete(&session).await? {
            DeleteOutcome::Deleted => (session.wire, Some("deleted")),
            DeleteOutcome::Expired(wire) => (wire, Some("expired")),
            DeleteOutcome::Missing => return Err(LifecycleError::SessionNotFound(id.into())),
        },
    };
    if let Some(acp) = acp {
        wire.insert("acp".into(), acp);
    }
    let mut body = json!({"session": wire});
    if let Some(disposition) = disposition {
        body["disposition"] = disposition.into();
    }
    Ok(body)
}

async fn check_identity(
    host: &impl AcpLifecycleHost,
    session: &AcpSession,
) -> Result<(), LifecycleError> {
    host.check_provider(&session.source)?;
    let saved = session
        .workspace_path
        .as_deref()
        .filter(|path| !path.to_string_lossy().trim().is_empty())
        .ok_or_else(|| {
            LifecycleError::WorkspaceIdentity("session workspace identity is absent".into())
        })?;
    let paths = host.workspace_paths(&session.project_id, saved).await?;
    if !paths.workspace.is_absolute()
        || !paths
            .registered_roots
            .iter()
            .any(|root| root.is_absolute() && paths.workspace.starts_with(root))
    {
        return Err(LifecycleError::WorkspaceIdentity(format!(
            "session workspace {:?} is outside the project root and its registered worktrees",
            saved.as_os_str()
        )));
    }
    host.check_sandbox_policy(session)?;
    if host
        .lookup(&session.id)
        .await?
        .is_none_or(|current| current.workspace_generation != session.workspace_generation)
    {
        return Err(LifecycleError::WorkspaceIdentity(
            "session workspace identity changed before launch".into(),
        ));
    }
    Ok(())
}

async fn expire(
    host: &impl AcpLifecycleHost,
    session: AcpSession,
) -> Result<Map<String, Value>, LifecycleError> {
    let updated = host.expire(&session).await?;
    Ok(updated.map_or(session.wire, |row| row.wire))
}

fn json_response(status: StatusCode, body: Value) -> Response<Body> {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
