//! The test grant claimant: a family that binds synthetic copies of three `_GRANT_ROUTES` rows
//! (grant_auth.py:85-163), one of each requirement shape, and claims every request on them with
//! `claims_row`, refusals included. Its handler records the admission and the verified
//! credential the front door attached. This family exists only in tests. In production only the
//! code-index family binds the runtime-grant class.

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request};
use axum::routing::any;
use gobby_core::admission::grant::{
    BrokerOperation, GrantBearer, GrantRequirement, RequiredCapability, claims_row,
};
use gobby_core::admission::{self, Admission, BrowserScope, Caller, ObjectScope};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{RouteClaim, RouteFamily};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::internal_call::VerifiedCredential;

/// The daemon-mode row: POST /api/embeddings requires `embed` in mode `daemon`.
pub(crate) const EMBED: &str = "/api/embeddings";
/// The bare-name row: GET /api/embeddings/status requires `embed` in any available mode.
pub(crate) const EMBED_STATUS: &str = "/api/embeddings/status";
/// The broker-operation row: POST /api/code-index/invalidate requires the `qdrant`
/// `invalidate_projection` operation.
pub(crate) const INVALIDATE: &str = "/api/code-index/invalidate";

/// The `qdrant` operation the broker-operation row requires.
pub(crate) const INVALIDATE_OPERATION: BrokerOperation = BrokerOperation {
    kind: "invalidate_projection",
    method: "POST",
    path: INVALIDATE,
};

/// The three rows, one of each shape.
pub(crate) static ROWS: [GrantRequirement; 3] = [
    GrantRequirement {
        method: Method::POST,
        path: EMBED,
        effectful: true,
        required: RequiredCapability {
            name: "embed",
            mode: Some("daemon"),
            operation: None,
        },
    },
    GrantRequirement {
        method: Method::GET,
        path: EMBED_STATUS,
        effectful: false,
        required: RequiredCapability {
            name: "embed",
            mode: None,
            operation: None,
        },
    },
    GrantRequirement {
        method: Method::POST,
        path: INVALIDATE,
        effectful: true,
        required: RequiredCapability {
            name: "qdrant",
            mode: None,
            operation: Some(INVALIDATE_OPERATION),
        },
    },
];

/// The answer the claimant's handler gives.
pub(crate) const NATIVE: &str = "native";

/// What the handler saw: the admission in a few words and the verified credential.
pub(crate) type Served = (String, Option<VerifiedCredential>);

/// A Native family binding `rows` under `prefixes`, with optional claim rows.
pub(crate) struct GrantClaimant {
    name: &'static str,
    prefixes: &'static [&'static str],
    rows: &'static [GrantRequirement],
    claims: &'static [RouteClaim],
    served: Arc<Mutex<Vec<Served>>>,
}

impl GrantClaimant {
    /// The claimant binding [`ROWS`] under the embeddings and code-index prefixes.
    pub(crate) fn leak(name: &'static str) -> &'static Self {
        Self::leak_with(name, &["/api/embeddings", "/api/code-index"], &ROWS, &[])
    }

    /// A claimant binding `rows` under `prefixes`, with the claim rows `claims`.
    pub(crate) fn leak_with(
        name: &'static str,
        prefixes: &'static [&'static str],
        rows: &'static [GrantRequirement],
        claims: &'static [RouteClaim],
    ) -> &'static Self {
        Box::leak(Box::new(Self {
            name,
            prefixes,
            rows,
            claims,
            served: Arc::default(),
        }))
    }

    /// Everything the handler saw since the last call.
    pub(crate) fn take_served(&self) -> Vec<Served> {
        std::mem::take(&mut *self.served.lock().expect("served record"))
    }
}

impl RouteFamily<FrontDoorState> for GrantClaimant {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        self.prefixes
    }

    fn router(&self) -> Router<FrontDoorState> {
        let served = Arc::clone(&self.served);
        let handler = move |request: Request<Body>| {
            let served = Arc::clone(&served);
            async move {
                let (parts, _) = request.into_parts();
                let credential = parts.extensions.get::<VerifiedCredential>().cloned();
                served
                    .lock()
                    .expect("served record")
                    .push((summary(admission::of(&parts)), credential));
                NATIVE
            }
        };
        self.rows.iter().fold(Router::new(), |router, row| {
            router.route(row.path, any(handler.clone()))
        })
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn claims(&self, parts: &Parts) -> bool {
        claims_row(parts, self.rows)
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        self.claims
    }

    fn grant_requirements(&self) -> &'static [GrantRequirement] {
        self.rows
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&SelectorScope)
    }
}

/// Serves a caller a class B cookie confines on every row under the selector checks alone, as
/// Python's browser confinement serves an allowed request whose selectors match. The same shape
/// as callers_replay.rs's `SelectorScope` (callers_replay.rs:240-247), mirrored because that one
/// is private to its module.
struct SelectorScope;

impl BrowserScope for SelectorScope {
    fn object_scope(&self, _method: &Method, _path: &str) -> Option<ObjectScope> {
        Some(ObjectScope::ProjectSelector)
    }
}

/// One admission in a few words: the grant principal's kind and project and the bearer for a
/// runtime-grant caller, the class for any other caller.
pub(crate) fn summary(admission: &Admission) -> String {
    match admission {
        Admission::Admitted(Caller::RuntimeGrant(caller)) => {
            let bearer = match &caller.bearer {
                GrantBearer::Operator { key_id, .. } => {
                    format!("operator {}", key_id.as_deref().unwrap_or("-"))
                }
                GrantBearer::BreakGlass => "break-glass".to_owned(),
                GrantBearer::Agent(claims) => format!("agent {}", claims.kind),
            };
            format!(
                "grant {:?} {} {bearer}",
                caller.principal.kind, caller.principal.project_id
            )
        }
        Admission::Admitted(other) => format!("{:?}", other.class()),
        Admission::Unauthenticated => "unauthenticated".to_owned(),
        Admission::Rejected(refusal) => format!(
            "rejected {} {}",
            refusal.status.as_u16(),
            refusal.code.unwrap_or("-")
        ),
    }
}
