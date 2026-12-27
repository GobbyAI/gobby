//! Dormant HTTP attention family.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, HeaderValue};
use axum::http::request::Parts;
use axum::http::{Method, Request, Response, StatusCode};
use axum::routing::get;
use gobby_core::admission::{self, Admission, BrowserScope, Caller, ObjectScope, Refusal};
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_terminals::inventory;
use gobby_terminals::ws::TerminalLease;
use gobby_terminals::ws_protocol::isoformat;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::attention::{AttentionRoster, AttentionState, AttentionStore, RosterEntry, RosterScope};
use crate::host::AttentionHost;

mod mounted;
mod updates;
pub use mounted::MountedAttention;
use updates::{AttentionUpdates, UpdateRoute};

pub const FAMILY_NAME: &str = "attention";
pub const ROSTER_PATH: &str = "/api/attention/roster";
const ROSTER_CLAIM: RouteClaim = RouteClaim {
    method: Some(Method::GET),
    path: PathMatch::Exact(ROSTER_PATH),
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
};
const CLAIMS: &[RouteClaim] = &[
    ROSTER_CLAIM,
    UpdateRoute::Metadata.claim(),
    UpdateRoute::Seen.claim(),
    UpdateRoute::Respond.claim(),
];

/// The dormant attention family uses the shared store and front-door admission.
pub struct AttentionFamily {
    store: Option<Arc<AttentionStore>>,
    terminal_lease: Option<Arc<TerminalLease>>,
    host: Option<Arc<dyn AttentionHost>>,
    updates: AttentionUpdates,
}

impl AttentionFamily {
    pub fn new(store: Option<Arc<AttentionStore>>) -> Self {
        Self {
            store,
            terminal_lease: None,
            host: None,
            updates: AttentionUpdates::new(),
        }
    }

    /// Project attach details through the installed terminal inventory when available.
    pub fn with_terminal_lease(mut self, lease: Arc<TerminalLease>) -> Self {
        self.terminal_lease = Some(lease);
        self
    }

    /// Supply terminal effects for native attention responses.
    pub fn with_attention_host(mut self, host: Arc<dyn AttentionHost>) -> Self {
        self.host = Some(host);
        self
    }

    async fn roster_response(
        store: Option<&AttentionStore>,
        terminal_lease: Option<&TerminalLease>,
        parts: &Parts,
    ) -> Response<Body> {
        let scope = match roster_scope(parts) {
            Ok(scope) => scope,
            Err(refusal) => return refusal.into_response(),
        };
        let Some(store) = store else {
            return unavailable();
        };
        let include_blocked_reasons = matches!(
            admission::of(parts),
            Admission::Admitted(Caller::ApiKey { .. })
        );
        match store
            .roster_with_blocked_reasons(scope, include_blocked_reasons)
            .await
        {
            Ok(roster) => json_response(
                StatusCode::OK,
                Self::roster_payload(roster, terminal_lease).await,
            ),
            Err(_) => unavailable(),
        }
    }

    async fn roster_payload(
        roster: AttentionRoster,
        terminal_lease: Option<&TerminalLease>,
    ) -> Value {
        let states: HashMap<_, _> = roster
            .snapshot
            .states
            .iter()
            .map(|state| (state.entry_id.as_str(), state))
            .collect();
        let mut entries = Vec::with_capacity(roster.entries.len());
        for entry in &roster.entries {
            let direct = states.get(entry.entry_id.as_str()).copied();
            let session = if entry.run_id.is_some() {
                entry
                    .session_id
                    .and_then(|id| states.get(format!("session:{id}").as_str()).copied())
            } else {
                direct
            };
            let terminal = match terminal_lease {
                Some(lease) => terminal_payload(lease, entry).await,
                None => None,
            };
            if entry.run_id.is_none() && terminal.is_none() && entry.task.is_none() {
                continue;
            }
            let mut payload = entry_payload(entry, direct, session, terminal);
            if let Some(metadata) = roster.snapshot.metadata.get(&entry.entry_id) {
                payload["metadata"] = json!({
                    "text": metadata.text, "expires_at": metadata.expires_at,
                });
            }
            entries.push(payload);
        }
        let mut payload = json!({
            "epoch": roster.snapshot.epoch,
            "seq": roster.snapshot.seq,
            "entries": entries,
        });
        if let Some(reasons) = roster.blocked_reasons_by_session {
            payload["blocked_reasons_by_session"] = json!(reasons);
        }
        payload
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for AttentionFamily {
    fn name(&self) -> &'static str {
        FAMILY_NAME
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/attention"]
    }

    fn router(&self) -> Router<S> {
        let store = self.store.clone();
        let terminal_lease = self.terminal_lease.clone();
        Router::new().route(
            ROSTER_PATH,
            get(move |request: Request<Body>| {
                let store = store.clone();
                let terminal_lease = terminal_lease.clone();
                async move {
                    let (parts, _) = request.into_parts();
                    Self::roster_response(store.as_deref(), terminal_lease.as_deref(), &parts).await
                }
            }),
        )
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        CLAIMS
    }

    fn claims(&self, parts: &Parts) -> bool {
        claimed(parts)
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&RosterOnly)
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a S,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            if ROSTER_CLAIM.matches(&parts.method, parts.uri.path(), false) {
                Err(Self::roster_response(
                    self.store.as_deref(),
                    self.terminal_lease.as_deref(),
                    &parts,
                )
                .await)
            } else if let Some((route, entry)) = UpdateRoute::matched(&parts) {
                Err(self
                    .updates
                    .serve(
                        self.store.as_ref(),
                        self.host.as_ref(),
                        route,
                        entry,
                        &parts,
                        body,
                    )
                    .await)
            } else {
                Ok(Request::from_parts(parts, body))
            }
        })
    }
}

fn claimed(parts: &Parts) -> bool {
    CLAIMS
        .iter()
        .any(|claim| claim.matches(&parts.method, parts.uri.path(), false))
}

/// A caller confined to one project reads the roster and nothing else.
struct RosterOnly;

impl BrowserScope for RosterOnly {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        ROSTER_CLAIM
            .matches(method, path, false)
            .then_some(ObjectScope::ProjectSelector)
    }
}

/// Normalize independently generated roster values in a comparison copy.
pub fn normalize_roster_comparison(roster: &mut Value) {
    if let Some(fields) = roster.as_object_mut() {
        fields.remove("blocked_reasons_by_session");
    }
    if let Some(epoch) = roster.get_mut("epoch").filter(|epoch| epoch.is_string()) {
        *epoch = Value::String(String::new());
    }
    if let Some(seq) = roster.get_mut("seq").filter(|seq| seq.is_u64()) {
        *seq = Value::from(0);
    }
    let Some(entries) = roster.get_mut("entries").and_then(Value::as_array_mut) else {
        return;
    };
    for entry in entries {
        if let Some(attention) = entry.get_mut("attention") {
            for key in ["attention_id", "since", "seen_at"] {
                if let Some(field) = attention.get_mut(key).filter(|field| field.is_string()) {
                    *field = Value::String(String::new());
                }
            }
        }
    }
}

fn roster_scope(parts: &Parts) -> Result<RosterScope, Refusal> {
    let unauthorized = |code| Refusal::new(StatusCode::UNAUTHORIZED, Some(code));
    match admission::of(parts) {
        Admission::Rejected(refusal) => Err(refusal.clone()),
        Admission::Unauthenticated => Err(unauthorized("missing_auth")),
        Admission::Admitted(caller) => match caller {
            Caller::ApiKey { .. } | Caller::Browser { .. } | Caller::BreakGlass => {
                Ok(RosterScope::AllProjects)
            }
            Caller::BrowserConfined(confinement) => Uuid::parse_str(&confinement.project_id)
                .map(RosterScope::Project)
                .map_err(|_| Refusal::new(StatusCode::FORBIDDEN, Some("browser_project_mismatch"))),
            Caller::AgentRenewal(_) => Err(unauthorized("capability_expired")),
            Caller::Agent(_)
            | Caller::RuntimeGrant(_)
            | Caller::Internal { .. }
            | Caller::DaemonOwned { .. } => Err(unauthorized("route_not_permitted")),
        },
    }
}

fn entry_payload(
    entry: &RosterEntry,
    direct: Option<&AttentionState>,
    session: Option<&AttentionState>,
    terminal: Option<Value>,
) -> Value {
    json!({
        "entry_id": entry.entry_id,
        "run_id": entry.run_id,
        "session_id": entry.session_id,
        "machine_id": entry.machine_id,
        "project_id": entry.project_id,
        "lifecycle_status": entry.lifecycle_status,
        "definition": entry.definition,
        "attention": direct.and_then(attention_payload).or_else(|| session.and_then(attention_payload)),
        "provider_error": session.and_then(provider_error_payload),
        "task": entry.task.as_ref().map(|task| json!({
            "id": task.id, "ref": task.reference, "title": task.title, "claim_holder": task.claimed,
        })),
        "status_line": entry.status_line,
        "parent_session_id": entry.parent_session_id,
        "provider": entry.provider,
        "model": entry.model,
        "model_display_name": entry.model_display_name,
        "terminal": terminal,
        "last_activity_at": isoformat(&entry.updated_at),
    })
}

fn attention_payload(state: &AttentionState) -> Option<Value> {
    Some(json!({
        "attention_id": state.attention_id,
        "state": state.state.as_deref()?,
        "reason": state.reason,
        "kind": state.kind,
        "fingerprint": state.fingerprint,
        "payload": state.payload,
        "since": state.since.as_ref().map(isoformat),
        "seen_at": state.seen_at.as_ref().map(isoformat),
    }))
}

fn provider_error_payload(state: &AttentionState) -> Option<Value> {
    let failure = state.payload.pointer("/turn_lifecycle/provider_error")?;
    let error_type = failure["error_type"]
        .as_str()
        .filter(|value| !value.is_empty())?;
    let message = failure["message"]
        .as_str()
        .filter(|value| !value.is_empty())?;
    let attempts = failure["attempts"].as_u64().filter(|&value| value > 0)?;
    let retryable = failure["retryable"].as_bool()?;
    let generation = failure["generation"].as_u64()?;
    Some(json!({
        "error_type": error_type, "message": message, "attempts": attempts,
        "retryable": retryable, "generation": generation,
    }))
}

async fn terminal_payload(lease: &TerminalLease, entry: &RosterEntry) -> Option<Value> {
    let terminal = lease.effects().terminal(entry.terminal_id?).await.ok()??;
    // Recheck the project after the roster snapshot, before resolving any locator.
    if terminal.project_id != entry.project_id || terminal.machine_id != entry.machine_id {
        return None;
    }
    let item = inventory::item(lease, &terminal, true).await;
    Some(json!({
        "terminal_id": item["terminal_id"], "backend": item["backend"],
        "state": item["state"], "attach": item["attach"],
    }))
}

fn unavailable() -> Response<Body> {
    json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": {"code": "attention_unavailable"}}),
    )
}

fn json_response(status: StatusCode, payload: Value) -> Response<Body> {
    let mut response = Response::new(Body::from(payload.to_string()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
}
