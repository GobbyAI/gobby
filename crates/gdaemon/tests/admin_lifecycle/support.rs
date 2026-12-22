use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::Request;
use futures_util::future::BoxFuture;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::route_family::RouteFamily;
use serde_json::Value;
use tokio::time::Instant;

use super::daemon::admin_lifecycle::admission::Caller;
use super::daemon::admin_lifecycle::handlers::RestartGate;
use super::daemon::admin_lifecycle::ports::*;
use super::daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use super::daemon::front_door::health::BackendState;
use super::daemon::front_door::routes::RouteTable;
use super::daemon::front_door::{FrontDoor, FrontDoorState};
use super::daemon::lifecycle::stop::control::StopControl;
use super::daemon::lifecycle::worker_handshake::RunnerMode;

#[derive(Debug, Clone, Copy)]
pub(crate) enum Failure {
    Unreachable,
    OddAnswer,
    Deadline,
}

pub(crate) struct Script {
    pub(crate) blockers: Result<Blockers, Failure>,
    pub managed: Result<ManagedVerdict, Failure>,
    pub protected: Result<Vec<Value>, Failure>,
    pub proof: Result<Option<String>, Failure>,
    pub blocked_handoff: Option<String>,
    pub handoff_unavailable: bool,
    pub preflight_recovered: AtomicBool,
    pub protected_calls: AtomicUsize,
    pub proof_calls: AtomicUsize,
    pub handoff_calls: AtomicUsize,
    pub managed_requests: Mutex<Vec<ManagedRequest>>,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            blockers: Ok(Blockers::default()),
            managed: Ok(ManagedVerdict::Admitted),
            protected: Ok(Vec::new()),
            proof: Ok(None),
            blocked_handoff: None,
            handoff_unavailable: false,
            preflight_recovered: AtomicBool::default(),
            protected_calls: AtomicUsize::default(),
            proof_calls: AtomicUsize::default(),
            handoff_calls: AtomicUsize::default(),
            managed_requests: Mutex::default(),
        }
    }
}

async fn answer<T>(result: Result<T, Failure>) -> Result<T, PortUnavailable> {
    match result {
        Ok(answer) => Ok(answer),
        Err(Failure::Deadline) => {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Err(PortUnavailable)
        }
        Err(Failure::Unreachable | Failure::OddAnswer) => Err(PortUnavailable),
    }
}

impl ManagedActivationPort for Script {
    fn admit(
        &self,
        request: ManagedRequest,
    ) -> BoxFuture<'_, Result<ManagedVerdict, PortUnavailable>> {
        self.managed_requests.lock().unwrap().push(request);
        Box::pin(answer(self.managed.clone()))
    }
}

impl ProtectedRunsPort for Script {
    fn protected_runs(
        &self,
        _caller: &Caller,
    ) -> BoxFuture<'_, Result<Vec<Value>, PortUnavailable>> {
        self.protected_calls.fetch_add(1, Ordering::Relaxed);
        if self.preflight_recovered.load(Ordering::Relaxed) {
            return Box::pin(async { Ok(Vec::new()) });
        }
        Box::pin(answer(self.protected.clone()))
    }
}

impl StartProofPort for Script {
    fn refusal(&self) -> BoxFuture<'_, Result<Option<String>, PortUnavailable>> {
        self.proof_calls.fetch_add(1, Ordering::Relaxed);
        if self.preflight_recovered.load(Ordering::Relaxed) {
            return Box::pin(async { Ok(None) });
        }
        Box::pin(answer(self.proof.clone()))
    }
}

impl NoticePort for Script {
    fn send(&self, _notice: Notice, _deadline: Instant) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

impl BlockerCounts for Script {
    fn counts(&self, _machine_id: &str) -> BoxFuture<'_, Result<Blockers, PortUnavailable>> {
        Box::pin(answer(self.blockers))
    }
}

impl HandoffGuardPort for Script {
    fn try_guard(&self, _machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
        self.handoff_calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async {
            if self.preflight_recovered.load(Ordering::Relaxed) {
                return Ok(HandoffGuard::new(Box::new(ScriptLease)));
            }
            if self.handoff_unavailable {
                return Err(GuardRefusal::Unavailable);
            }
            match &self.blocked_handoff {
                Some(message) => Err(GuardRefusal::Blocked(message.clone())),
                None => Ok(HandoffGuard::new(Box::new(ScriptLease))),
            }
        })
    }
}

struct ScriptLease;

impl HeldLease for ScriptLease {
    fn release(
        self: Box<Self>,
        _deadline: Instant,
    ) -> BoxFuture<'static, Result<(), PortUnavailable>> {
        Box::pin(async { Ok(()) })
    }
}

pub(crate) fn ports(script: Arc<Script>, stop: StopControl) -> AdminLifecyclePorts {
    AdminLifecyclePorts {
        managed: script.clone(),
        protected_runs: script.clone(),
        start_proof: script.clone(),
        notices: script.clone(),
        blockers: script.clone(),
        handoff: script,
        stop,
        restart_gate: RestartGate::default(),
        machine_id: "admin-lifecycle-test-machine".into(),
    }
}

pub(crate) fn context(
    home: &Path,
    mode: RunnerMode,
    ports: Option<AdminLifecyclePorts>,
) -> Arc<FamilyContext> {
    context_with_backend(home, mode, ports, None)
}

pub(crate) fn context_with_backend(
    home: &Path,
    mode: RunnerMode,
    ports: Option<AdminLifecyclePorts>,
    backend: Option<tokio::sync::watch::Receiver<gobby_core::family::BackendStatus>>,
) -> Arc<FamilyContext> {
    let mut extensions = Extensions::new();
    extensions.insert(mode);
    if let Some(ports) = ports {
        extensions.insert(ports);
    }
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Arc::new(FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    }))
}

struct Key;

impl KeyResolver for Key {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok(
                (key_hash == api_key_format::hash(&key())).then(|| KeyIdentity {
                    key_id: "fixture-key".into(),
                    machine_id: "fixture-machine".into(),
                    user_id: "fixture-user".into(),
                }),
            )
        })
    }
}

pub(crate) fn key() -> String {
    api_key_format::encode(&[29; 32])
}

pub(crate) fn state(target: SocketAddr, context: Arc<FamilyContext>) -> FrontDoorState {
    let auth = AuthState::new(
        "fixture-door-proof".into(),
        Some(Arc::new(Key)),
        Default::default(),
    )
    .expect("test front door auth");
    let mut state = FrontDoorState::new(target, BackendState::Down, Arc::new(auth));
    state.context = context;
    state
}

pub(crate) fn native_door(
    state: FrontDoorState,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
) -> FrontDoor {
    let routes = BTreeMap::from([("admin_lifecycle".into(), RouteBackend::Native)]);
    let table = RouteTable::new(families, &routes, &state);
    FrontDoor::new(state, table)
}

pub(crate) fn peer() -> SocketAddr {
    ([127, 0, 0, 1], 4321).into()
}

pub(crate) fn request(path: &str) -> axum::http::request::Builder {
    Request::post(path)
}

pub(crate) async fn write_w1_marker(
    home: &Path,
    stop: &StopControl,
    committed: super::daemon::lifecycle::stop::control::CommittedStop,
) {
    use super::daemon::lifecycle::shutdown_intent::{open_slot, publish_intent};

    let marker = committed.request.marker.expect("HTTP stop marker spec");
    let slot = stop.marker_slot().clone();
    let home = home.to_owned();
    let stop_id = committed.stop_id;
    open_slot(&slot, stop_id);
    let writer = tokio::task::spawn_blocking(move || {
        publish_intent(
            &home,
            &slot,
            stop_id,
            marker.source,
            marker.intent,
            Some(marker.details),
        )
    });
    join_w1_writer(writer).await;
}

/// How long a test waits for a W1 marker writer before calling it hung. MARKER_IO bounds the
/// supervisor's own write, which treats a miss as handled; a test's write lands however long the
/// disk takes to flush it, so this only catches a writer that never returns.
const W1_WRITER_HANG: Duration = Duration::from_secs(30);

/// Awaits a W1 marker writer running on the blocking pool and asserts it renamed the marker
/// into place.
pub(crate) async fn join_w1_writer(
    writer: tokio::task::JoinHandle<
        std::io::Result<super::daemon::lifecycle::shutdown_intent::Published>,
    >,
) {
    use super::daemon::lifecycle::shutdown_intent::Published;

    let published = tokio::time::timeout(W1_WRITER_HANG, writer)
        .await
        .expect("W1 marker writer hung")
        .expect("marker writer joined")
        .expect("marker published");
    assert!(matches!(published, Published::Renamed));
}
