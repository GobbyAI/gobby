//! The hub's node-admission authority and the node's transport to the hub, for
//! `POST /api/nodes/admission`.
//!
//! The hub answers each lookup the Projects family makes: an API key through the key
//! resolver, a class A session through the session verifier, and a class B credential
//! through the browser-testing owner. The node sends its question through the relay to
//! the hub, under its own hub key, and returns the hub's status and body unchanged.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use bytes::Bytes;
use gobby_core::admission::{
    ApiKeyIdentity, AuthorityUnavailable, ClassBLookup, NODE_ADMISSION_PATH,
    NodeAdmissionAuthority, NodeAdmissionRequest, NodeAdmissionTransport, NodeTransportError,
};
use gobby_core::family::Extensions;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::front_door::admission::browser::BrowserTesting;
use crate::front_door::admission::cookie::SessionCookieVerifier;
use crate::front_door::auth::KeyResolver;
use crate::state::NodeServices;

/// The longest a project lookup may run before it is unavailable.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);

/// The largest hub answer a node reads. An answer is a few hundred bytes.
const ANSWER_LIMIT: usize = 1024 * 1024;

/// The hub's lookups for the node-admission endpoint, read from the hub's own stores.
pub struct HubNodeAdmission {
    keys: Option<Arc<dyn KeyResolver>>,
    pool: Arc<Pool>,
    sessions: SessionCookieVerifier,
    browser: BrowserTesting,
    hub_machine_id: String,
}

impl HubNodeAdmission {
    /// The authority over `keys` and `pool`, with class B decided by `browser`, on the hub
    /// whose machine is `hub_machine_id`.
    pub fn new(
        keys: Option<Arc<dyn KeyResolver>>,
        pool: Arc<Pool>,
        browser: BrowserTesting,
        hub_machine_id: String,
    ) -> Self {
        let sessions = SessionCookieVerifier::new(Arc::clone(&pool));
        Self {
            keys,
            pool,
            sessions,
            browser,
            hub_machine_id,
        }
    }
}

impl NodeAdmissionAuthority for HubNodeAdmission {
    fn resolve_api_key<'a>(
        &'a self,
        sha256: &'a str,
    ) -> BoxFut<'a, Result<Option<ApiKeyIdentity>, AuthorityUnavailable>> {
        Box::pin(async move {
            let Some(keys) = self.keys.as_ref() else {
                return Err(AuthorityUnavailable);
            };
            let identity = keys.resolve(sha256).await.map_err(|error| {
                tracing::warn!(error = %error, "node admission key lookup failed");
                AuthorityUnavailable
            })?;
            Ok(identity.map(|identity| ApiKeyIdentity {
                user_id: identity.user_id,
                machine_id: identity.machine_id,
            }))
        })
    }

    fn class_a_session<'a>(
        &'a self,
        sha256: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            self.sessions.user_for_hash(sha256).await.map_err(|error| {
                tracing::warn!(error = %error, "node admission session lookup failed");
                AuthorityUnavailable
            })
        })
    }

    fn class_b<'a>(&'a self, sha256: &'a str) -> BoxFut<'a, ClassBLookup> {
        Box::pin(async move {
            match &self.browser {
                BrowserTesting::Python => ClassBLookup::OwnerPython,
                BrowserTesting::Native { registry, liveness } => {
                    let Some(session) = registry.get_by_hash(sha256) else {
                        return ClassBLookup::NotLive;
                    };
                    if !liveness.is_live(&session.claims).await {
                        return ClassBLookup::NotLive;
                    }
                    ClassBLookup::Live {
                        user_id: session.user_id,
                        project_id: session.claims.project_id,
                        session_id: session.claims.session_id,
                    }
                }
            }
        })
    }

    fn project_live<'a>(
        &'a self,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            // A text that is no UUID names no row, and is not an unavailable lookup.
            if Uuid::parse_str(project_id).is_err() {
                return Ok(false);
            }
            live_project(&self.pool, project_id).await.map_err(|error| {
                tracing::warn!(error = %error, "node admission project lookup failed");
                AuthorityUnavailable
            })
        })
    }

    fn hub_machine_id(&self) -> String {
        self.hub_machine_id.clone()
    }
}

/// Whether a live project row has `project_id`.
async fn live_project(pool: &Pool, project_id: &str) -> anyhow::Result<bool> {
    let client = pool.get().await?;
    let row = tokio::time::timeout(
        STATEMENT_TIMEOUT,
        client.query_opt(
            "SELECT 1 FROM projects WHERE id = $1::text::uuid AND deleted_at IS NULL",
            &[&project_id],
        ),
    )
    .await??;
    Ok(row.is_some())
}

/// Installs the hub's node-admission authority in the family context's extensions, where
/// the Projects family reads it when it starts.
pub fn install(extensions: &mut Extensions, authority: HubNodeAdmission) {
    let shared: Arc<dyn NodeAdmissionAuthority> = Arc::new(authority);
    extensions.insert(shared);
}

/// The node's transport to the hub's admission endpoint. The question is sent as JSON
/// through the relay under the node's own hub key, and the hub's status and body come back
/// unchanged, so the node checker decides what they mean.
pub struct HubAdmissionTransport {
    node: Arc<NodeServices>,
}

impl HubAdmissionTransport {
    /// A transport over the node's relay and bootstrap.
    pub fn new(node: Arc<NodeServices>) -> Self {
        Self { node }
    }
}

impl NodeAdmissionTransport for HubAdmissionTransport {
    fn admit<'a>(
        &'a self,
        request: &'a NodeAdmissionRequest,
    ) -> BoxFut<'a, Result<(StatusCode, Bytes), NodeTransportError>> {
        Box::pin(async move {
            let other =
                |error: &dyn std::fmt::Display| NodeTransportError::Other(error.to_string());
            let home = self
                .node
                .bootstrap_path
                .parent()
                .ok_or_else(|| NodeTransportError::Other("bootstrap has no parent".to_owned()))?
                .to_owned();
            let key = tokio::task::spawn_blocking(move || {
                gobby_core::local_token::read_api_key_at(&home)
            })
            .await
            .map_err(|error| other(&error))?
            .map_err(|error| other(&error))?;
            let body = serde_json::to_vec(request).map_err(|error| other(&error))?;
            let hub_request = Request::builder()
                .method("POST")
                .uri(NODE_ADMISSION_PATH)
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .map_err(|error| other(&error))?;
            let response = self.node.relay.forward(hub_request).await;
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), ANSWER_LIMIT)
                .await
                .map_err(|error| other(&error))?;
            Ok((status, bytes))
        })
    }
}
