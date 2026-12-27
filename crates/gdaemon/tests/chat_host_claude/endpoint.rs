//! Two configured generation endpoints, `fixture` and `second`, and the server behind them.
use std::sync::{Mutex, MutexGuard};

use axum::http::{HeaderMap, StatusCode};
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::{AiState, LocalStore};
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::json;
use tokio::sync::watch;

use super::*;

pub(super) const BASE: &str = "http://127.0.0.1:9123/v1";
pub(super) const KEY: &str = "synthetic-endpoint-key";
/// A key whose stored secret does not open, and one that has no stored secret.
pub(super) const LOCKED: &str = "$secret:locked";
pub(super) const LOST: &str = "$secret:lost";

#[derive(Default)]
pub(super) struct Answers {
    /// The context limit the server reports for each model.
    pub limit: Option<u32>,
    pub down: bool,
}

/// Lists the models `served` and `other`.
#[derive(Default)]
struct Models(Mutex<Answers>);

impl AiHost for Models {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        let (limit, down) = {
            let answers = self.0.lock().unwrap();
            (answers.limit, answers.down)
        };
        let list = ["served", "other"].map(|id| json!({"id": id, "context_length": limit}));
        let answer = if down {
            Err(TransportError::Timeout)
        } else {
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: json!({"data": list}).to_string().into(),
            })
        };
        Box::pin(async { answer })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("a preparation runs no command")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        panic!("a preparation looks up no program")
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

/// Opens no sealed secret.
struct Locked;

impl SecretSource for Locked {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        Box::pin(async { Err(SecretError::Undecryptable) })
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("a key is read from its own snapshot's binding")
    }
}

type Snapshot = Option<Arc<AiConfigSnapshot>>;

fn snapshot(base: &str, key: Option<&str>) -> Snapshot {
    let prefix = "ai.generation.endpoints";
    let mut values = json!({
        format!("{prefix}.fixture.api_base"): base,
        format!("{prefix}.fixture.model"): "served",
        format!("{prefix}.fixture.protocol"): "openai-compatible",
        format!("{prefix}.second.api_base"): "http://127.0.0.1:9124/v1",
        format!("{prefix}.second.model"): "served",
        format!("{prefix}.second.protocol"): "openai-compatible",
    });
    if let Some(key) = key {
        values[format!("{prefix}.fixture.api_key")] = json!(key);
    }
    let document = serde_json::from_value(json!({
        "desired_values": {},
        "active_values": values,
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {format!("{prefix}.fixture.api_key"): {
            "reference": LOCKED,
            "fingerprint": "synthetic-fingerprint",
            "sealed": "synthetic-sealed",
        }},
    }))
    .expect("a configuration document");
    let active = ActiveState {
        revision: 1,
        document,
    };
    let snapshot = AiConfigSnapshot::from_active(active, DEPLOYMENT).expect("a configuration");
    Some(Arc::new(snapshot))
}

pub(super) struct Endpoints {
    models: Arc<Models>,
    config: watch::Sender<Snapshot>,
}

impl Endpoints {
    /// With a store, the context limit of a local server is observed and kept there.
    pub fn new(key: Option<&str>, store: Option<LocalStore>) -> (Self, Arc<AiState>) {
        let (config, receiver) = watch::channel(snapshot(BASE, key));
        let models = Arc::new(Models::default());
        let ai = AiState::with_serve_pool(receiver, Arc::new(Locked), models.clone(), store);
        (Self { models, config }, ai)
    }

    /// Serve the chats of `port`, with observation when it has a database.
    pub fn serve(port: &mut ClaudeChatPort, key: Option<&str>, observed: bool) -> Self {
        let store = observed.then(|| LocalStore {
            pool: port.pool.clone(),
            machine_id: port.machine_id.to_string(),
        });
        let (endpoints, ai) = Self::new(key, store);
        port.ai = ai;
        endpoints
    }

    pub fn configure(&self, base: &str, key: Option<&str>) {
        self.config.send_replace(snapshot(base, key));
    }

    pub fn answers(&self) -> MutexGuard<'_, Answers> {
        self.models.0.lock().unwrap()
    }
}
