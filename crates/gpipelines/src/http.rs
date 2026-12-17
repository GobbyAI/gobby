//! Dormant HTTP surface for pipeline definitions.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use gobby_core::route_family::{BoxFut, RouteFamily};
use uuid::Uuid;

use crate::store::PipelineStore;

const DEFINITIONS: &str = "/api/pipelines/definitions";

/// Observer for a committed pipeline definition mutation.
pub type DefinitionObserver = Arc<dyn Fn(&'static str, Uuid) + Send + Sync>;

/// The native pipeline definition routes.
pub struct PipelineDefinitions;

impl PipelineDefinitions {
    /// Construct the dormant family.
    pub fn new(_store: Arc<PipelineStore>, _observer: DefinitionObserver) -> Self {
        Self
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for PipelineDefinitions {
    fn name(&self) -> &'static str {
        "pipelines"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[DEFINITIONS]
    }

    fn router(&self) -> Router<S> {
        Router::new()
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        _request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async {
            let mut response = Response::new(Body::from("{}"));
            *response.status_mut() = StatusCode::NOT_IMPLEMENTED;
            Err(response)
        })
    }
}
