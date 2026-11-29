use std::sync::Arc;

use axum::http::{HeaderMap, Method, StatusCode};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::time::Instant;

use super::admission::Caller;
use crate::lifecycle::stop::control::StopControl;

pub struct AdminLifecyclePorts {
    pub cookie: Arc<dyn CookiePort>,
    pub managed: Arc<dyn ManagedActivationPort>,
    pub protected_runs: Arc<dyn ProtectedRunsPort>,
    pub start_proof: Arc<dyn StartProofPort>,
    pub notices: Arc<dyn NoticePort>,
    pub blockers: Arc<dyn BlockerCounts>,
    pub handoff: Arc<dyn HandoffGuardPort>,
    pub stop: StopControl,
    pub machine_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PortUnavailable;

pub trait CookiePort: Send + Sync {
    fn session_live(&self, cookie: &str) -> BoxFuture<'_, Result<bool, PortUnavailable>>;
}

#[derive(Debug, PartialEq, Eq)]
pub struct SignedHeaders {
    pub payload: String,
    pub nonce: String,
    pub mac: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ManagedRequest {
    pub method: Method,
    pub raw_path: String,
    pub raw_query: Bytes,
    pub body: Bytes,
    pub signed: Option<SignedHeaders>,
    pub bearer: Option<String>,
    pub identity: HeaderMap,
}

#[derive(Debug, Clone)]
pub enum ManagedVerdict {
    Admitted,
    Refused { status: StatusCode, body: Value },
}

pub trait ManagedActivationPort: Send + Sync {
    fn admit(
        &self,
        request: ManagedRequest,
    ) -> BoxFuture<'_, Result<ManagedVerdict, PortUnavailable>>;
}

pub trait ProtectedRunsPort: Send + Sync {
    fn protected_runs(&self, caller: &Caller)
    -> BoxFuture<'_, Result<Vec<Value>, PortUnavailable>>;
}

pub trait StartProofPort: Send + Sync {
    fn refusal(&self) -> BoxFuture<'_, Result<Option<String>, PortUnavailable>>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    Hold,
    Back,
}

pub trait NoticePort: Send + Sync {
    fn send(&self, notice: Notice, deadline: Instant) -> BoxFuture<'_, ()>;
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Blockers {
    pub agent_runs: i64,
    pub cron_runs: i64,
}

pub trait BlockerCounts: Send + Sync {
    fn counts(&self, machine_id: &str) -> BoxFuture<'_, Result<Blockers, PortUnavailable>>;
}

#[derive(Debug)]
pub struct HandoffGuard(());

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardRefusal {
    Blocked(String),
    Unavailable,
}

pub trait HandoffGuardPort: Send + Sync {
    fn try_guard(&self, machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>>;
}
