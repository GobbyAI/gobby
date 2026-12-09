//! Pure route-family ownership and positive provider health fixture contracts.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use axum::http::Request;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::providers::health::{ProviderHealth, WebChatHealth};
use gobby_ai::providers::list::provider_list_data;
use gobby_ai::{PROVIDERS, ProvidersFamily};
use gobby_core::route_family::{BoxFut, RouteFamily};
use serde_json::json;

use super::registry::{FixtureHost, state};

struct HealthyFixture;

impl WebChatHealth for HealthyFixture {
    fn health(&self, _provider: &str) -> ProviderHealth {
        ProviderHealth {
            available: true,
            startup_error: None,
        }
    }
}

fn claims(family: &ProvidersFamily, uri: &str) -> bool {
    let (parts, ()) = Request::get(uri).body(()).unwrap().into_parts();
    RouteFamily::<()>::claims(family, &parts)
}

#[test]
fn web_chat_health_seam_contract() {
    for uri in [
        "/api/providers",
        "/api/providers/models",
        "/api/providers/agy/usage",
    ] {
        assert!(!claims(&PROVIDERS, uri), "no health source: {uri}");
    }
    let family = ProvidersFamily::with_services(
        Arc::new(HealthyFixture),
        state(json!({}), Arc::new(FixtureHost::default())),
    );
    assert!(
        claims(&family, "/api/providers"),
        "a configured health source enables the provider list route"
    );
}

#[tokio::test]
async fn provider_list_matches_python() {
    let ai = state(
        json!({
            "ai.generation.endpoints.local.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.local.model": "fixture-model",
            "ai.generation.endpoints.responses.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.responses.model": "fixture-responses",
            "ai.generation.endpoints.responses.wire_api": "responses",
        }),
        Arc::new(FixtureHost::default()),
    );
    let body = provider_list_data(&ai, &HealthyFixture).await;
    let rows = body["providers"].as_array().expect("provider list array");
    let names: Vec<_> = rows
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["claude", "codex", "droid", "grok", "agy", "endpoint:local"],
        "canonical CLI order followed by configured Chat Completions endpoints"
    );
    assert_eq!(rows[0]["display_name"], "Claude Code");
    assert_eq!(rows[0]["installed"], false);
    assert_eq!(rows[0]["available"], false);
    assert_eq!(rows[0]["path"], serde_json::Value::Null);
    assert_eq!(rows[1]["display_name"], "Codex");
    assert_eq!(rows[1]["available"], true);
    assert_eq!(rows[3]["available"], false);
    assert_eq!(
        rows[5],
        json!({
            "name": "endpoint:local",
            "available": false,
            "path": null,
            "startup_error": null,
            "display_name": "Local: OpenAI Compatible",
            "installed": true,
            "deprecated": false,
            "deprecation_message": null,
            "supports_web_chat": false,
            "supports_agent_spawn": false,
            "unavailable_reason": "Generic OpenAI-compatible endpoints are unavailable for web chat"
        })
    );
}

const CLI_PROVIDER_COUNT: usize = 5;
const RENDEZVOUS: Duration = Duration::from_secs(1);
const SLOW_PROVIDER: &str = "claude";

#[derive(Default)]
struct Probes {
    entered: HashSet<String>,
    peers: Vec<(String, usize)>,
    finished: Vec<String>,
}

/// A synthetic `PATH` lookup: each probe waits for every CLI probe to start, the first
/// registry entry then stays slow, and no probe reads the real filesystem.
#[derive(Default)]
struct OverlapHost {
    probes: Mutex<Probes>,
    arrived: Condvar,
}

impl AiHost for OverlapHost {
    fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("the provider list sends no provider traffic");
    }

    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the provider list runs no CLI");
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        let mut probes = self.probes.lock().unwrap();
        probes.entered.insert(name.to_owned());
        self.arrived.notify_all();
        let (mut probes, _) = self
            .arrived
            .wait_timeout_while(probes, RENDEZVOUS, |probes| {
                probes.entered.len() < CLI_PROVIDER_COUNT
            })
            .unwrap();
        let peers = probes.entered.len();
        probes.peers.push((name.to_owned(), peers));
        drop(probes);
        if name == SLOW_PROVIDER {
            std::thread::sleep(Duration::from_millis(100));
        }
        self.probes.lock().unwrap().finished.push(name.to_owned());
        // No path for agy keeps the version gate from reading a real executable identity.
        (name != "agy").then(|| PathBuf::from(format!("/synthetic/{name}")))
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

#[tokio::test]
async fn provider_probes_overlap_and_keep_registry_order() {
    let host = Arc::new(OverlapHost::default());
    let ai = state(json!({}), Arc::<OverlapHost>::clone(&host));
    let body = provider_list_data(&ai, &HealthyFixture).await;
    let rows = body["providers"].as_array().expect("provider list array");
    let names: Vec<_> = rows
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        ["claude", "codex", "droid", "grok", "agy"],
        "rows keep registry order whatever order the probes finish in"
    );
    assert_eq!(rows[0]["path"], "/synthetic/claude");
    let probes = host.probes.lock().unwrap();
    for (name, peers) in &probes.peers {
        assert_eq!(
            *peers, CLI_PROVIDER_COUNT,
            "the {name} probe overlaps every other CLI probe"
        );
    }
    assert_eq!(
        probes.finished.last().map(String::as_str),
        Some(SLOW_PROVIDER),
        "a slow probe does not delay the others"
    );
}
