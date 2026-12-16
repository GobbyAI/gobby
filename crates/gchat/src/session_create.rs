//! Dormant HTTP entry point for creating a durable web-chat session.

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::SessionRow;
use uuid::Uuid;

pub const PATH: &str = "/api/sessions/web-chat";

#[derive(Debug, PartialEq, Eq)]
pub struct Registration {
    pub project_id: String,
    pub machine_id: Uuid,
    pub source: &'static str,
    pub model: Option<String>,
    pub is_local: bool,
    pub chat_mode: Option<String>,
    pub sandbox_enabled: bool,
    pub sandbox_policy_hash: String,
}

pub struct RegistrationContext {
    pub machine_id: Uuid,
    pub is_local: bool,
    pub sandbox_policy_hash: String,
}

#[derive(Debug, Clone)]
pub enum CreateError {
    InvalidValue(String),
    MachineNotRegistered(String),
    Internal,
}

pub trait SessionCreateHost: Send + Sync {
    fn resolve_project<'a>(
        &'a self,
        cwd: Option<&'a str>,
    ) -> BoxFut<'a, Result<String, CreateError>>;
    fn registration_context(
        &self,
        source: &str,
        model: Option<&str>,
    ) -> Result<RegistrationContext, CreateError>;
    fn register(&self, input: Registration) -> BoxFut<'_, Result<SessionRow, CreateError>>;
}

/// Request handler to be mounted with the durable session owner at activation.
pub struct SessionCreateRoute<H> {
    host: Option<H>,
}

impl<H: SessionCreateHost> SessionCreateRoute<H> {
    pub fn new(host: Option<H>) -> Self {
        Self { host }
    }

    pub async fn serve(&self, _request: Request<Body>) -> Response<Body> {
        let _ = &self.host;
        let mut response = Response::new(Body::from("null"));
        *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
        response
    }
}
