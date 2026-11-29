use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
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
    pub managed: Result<ManagedVerdict, Failure>,
    pub cookie: Result<bool, Failure>,
    pub managed_requests: Mutex<Vec<ManagedRequest>>,
    pub cookies: Mutex<Vec<String>>,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            managed: Ok(ManagedVerdict::Admitted),
            cookie: Ok(true),
            managed_requests: Mutex::default(),
            cookies: Mutex::default(),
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

impl CookiePort for Script {
    fn session_live(&self, cookie: &str) -> BoxFuture<'_, Result<bool, PortUnavailable>> {
        self.cookies.lock().unwrap().push(cookie.to_owned());
        Box::pin(answer(self.cookie))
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
        Box::pin(async { Ok(Vec::new()) })
    }
}

impl StartProofPort for Script {
    fn refusal(&self) -> BoxFuture<'_, Result<Option<String>, PortUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

impl NoticePort for Script {
    fn send(&self, _notice: Notice, _deadline: Instant) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

impl BlockerCounts for Script {
    fn counts(&self, _machine_id: &str) -> BoxFuture<'_, Result<Blockers, PortUnavailable>> {
        Box::pin(async { Ok(Blockers::default()) })
    }
}

impl HandoffGuardPort for Script {
    fn try_guard(&self, _machine_id: &str) -> BoxFuture<'_, Result<HandoffGuard, GuardRefusal>> {
        Box::pin(async { Err(GuardRefusal::Unavailable) })
    }
}

pub(crate) fn ports(script: Arc<Script>, stop: StopControl) -> AdminLifecyclePorts {
    AdminLifecyclePorts {
        cookie: script.clone(),
        managed: script.clone(),
        protected_runs: script.clone(),
        start_proof: script.clone(),
        notices: script.clone(),
        blockers: script.clone(),
        handoff: script,
        stop,
        machine_id: "admin-lifecycle-test-machine".into(),
    }
}

pub(crate) fn context(
    home: &Path,
    mode: RunnerMode,
    ports: Option<AdminLifecyclePorts>,
) -> Arc<FamilyContext> {
    let mut extensions = Extensions::new();
    extensions.insert(mode);
    if let Some(ports) = ports {
        extensions.insert(ports);
    }
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    Arc::new(FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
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
