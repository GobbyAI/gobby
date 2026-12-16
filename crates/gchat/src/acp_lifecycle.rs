//! Dormant HTTP lifecycle for persisted ACP-backed web-chat sessions.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};

pub const CLOSE_PATH: &str = "/api/sessions/{session_id}/acp/close";
pub const DELETE_PATH: &str = "/api/sessions/{session_id}/acp/delete";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Close,
    Delete,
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

/// Real paths resolved from the saved workspace and the owning project's registered roots.
pub struct WorkspacePaths {
    pub workspace: PathBuf,
    pub registered_roots: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    Referenced,
    Missing,
}

#[derive(Clone, Debug)]
pub enum LifecycleError {
    ProviderUnavailable(String),
    WorkspaceIdentity(String),
    CapabilityUnsupported,
    Internal,
}

pub trait AcpLifecycleHost: Send + Sync {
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
    fn invoke<'a>(
        &'a self,
        operation: Operation,
        session: &'a AcpSession,
    ) -> BoxFut<'a, Result<(), LifecycleError>>;
    /// Use the canonical expiry transition, including its existing event publication.
    fn expire<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<AcpSession>, LifecycleError>>;
    /// Use the canonical delete transition. Only a referencing FK maps to `Referenced`.
    fn delete<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<DeleteOutcome, LifecycleError>>;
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
        _request: Request<Body>,
        _id: &str,
        _operation: Operation,
    ) -> Response<Body> {
        let _ = &self.host;
        let mut response = Response::new(Body::from("null"));
        *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
        response
    }
}
