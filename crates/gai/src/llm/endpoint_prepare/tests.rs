use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::http::header::{AUTHORIZATION, LOCATION};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;

use super::*;
use crate::config::{AiConfigSnapshot, ConfigError, ConfigViolation, SecretSource};
use crate::host::{
    AiHost, CommandError, CommandOutput, GenerationTransportError, HostRequest, HostResponse,
    TransportError,
};

#[path = "tests/launch.rs"]
mod launch;

const ORIGIN: &str = "http://127.0.0.1:9123";
const MOVED: &str = "http://127.0.0.1:9124";
/// A server that every machine reaches at the same address.
const SHARED: &str = "https://models.example.test";
const KEY: &str = "synthetic-endpoint-key";
const OTHER_KEY: &str = "another-synthetic-key";
/// A key whose stored secret does not open, and one that has no stored secret.
const LOCKED: &str = "$secret:locked";
const LOST: &str = "$secret:lost";
const PRIVATE: &str = "private provider text";
const PROTOCOLS: [&str; 4] = ["openai-compatible", "vllm", "lmstudio", "ollama"];

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    Status(StatusCode),
    Redirect,
    Body(&'static str),
    Connect,
    Timeout,
    Retired,
    /// The response never ends.
    Hang,
}

#[derive(Default)]
struct Server {
    models: Vec<&'static str>,
    loaded: Vec<String>,
    /// The LM Studio list, in place of one made from `models` and `loaded`.
    catalogue: Option<Value>,
    /// Runs once, while the first request is answered.
    during: Option<Box<dyn FnOnce() + Send>>,
    ungranted: bool,
    /// The request whose log line contains this text fails.
    fault: Option<(&'static str, Fault)>,
    log: Vec<String>,
    seen: Vec<(String, Option<String>)>,
    /// How often a sealed secret was to be opened.
    opened: usize,
}

#[derive(Default)]
struct Fixture(Mutex<Server>);

impl Fixture {
    fn server(&self) -> MutexGuard<'_, Server> {
        self.0.lock().unwrap()
    }

    fn answer(&self, request: &HostRequest) -> Result<HostResponse, Fault> {
        let mut server = self.server();
        let path = request
            .url
            .strip_prefix(ORIGIN)
            .or_else(|| request.url.strip_prefix(SHARED))
            .unwrap_or(&request.url)
            .to_owned();
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let subject = ["instance_id", "model"]
            .iter()
            .find_map(|key| body[*key].as_str())
            .unwrap_or_default()
            .to_owned();
        let keep_alive = body["keep_alive"].as_i64();
        let mut line = format!("{} {path}", request.method);
        if !subject.is_empty() {
            line.push(' ');
            line.push_str(&subject);
        }
        if let Some(keep_alive) = keep_alive {
            line.push_str(&format!(" {keep_alive}"));
        }
        server.log.push(line.clone());
        let auth = request
            .headers
            .get(AUTHORIZATION)
            .map(|value| value.to_str().unwrap().to_owned());
        server.seen.push((request.url.clone(), auth));
        if let Some(during) = server.during.take() {
            during();
        }
        let mut headers = HeaderMap::new();
        if let Some((part, fault)) = server.fault
            && line.contains(part)
        {
            let (status, body) = match fault {
                Fault::Status(status) => (status, PRIVATE),
                Fault::Redirect => {
                    headers.insert(LOCATION, HeaderValue::from_static("http://127.0.0.1:9/"));
                    (StatusCode::TEMPORARY_REDIRECT, "")
                }
                Fault::Body(body) => (StatusCode::OK, body),
                other => return Err(other),
            };
            return Ok(HostResponse {
                status,
                headers,
                body: body.into(),
            });
        }
        let reply = match path.as_str() {
            "/v1/models" | "/team/v1/models" => {
                json!({"data": server.models.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()})
            }
            "/api/v1/models" if server.catalogue.is_some() => json!(server.catalogue),
            "/api/v1/models" => {
                let loaded = server.loaded.clone();
                json!({"models": server.models.iter().map(|key| {
                    let mine: Vec<_> = loaded.iter().filter(|id| *id == key).collect();
                    json!({
                        "key": key,
                        "loaded_instances": mine.iter().map(|id| json!({"id": id})).collect::<Vec<_>>(),
                    })
                }).collect::<Vec<_>>()})
            }
            "/api/ps" => {
                json!({"models": server.loaded.iter().map(|id| json!({"model": id})).collect::<Vec<_>>()})
            }
            "/api/v1/models/load" => {
                server.loaded.push(subject);
                json!({})
            }
            "/api/v1/models/unload" => {
                server.loaded.retain(|id| *id != subject);
                json!({})
            }
            "/api/chat" if request.method == Method::POST => {
                server.loaded.retain(|id| *id != subject);
                if keep_alive != Some(0) {
                    server.loaded.push(subject);
                }
                json!({})
            }
            other => panic!("unexpected request path {other}"),
        };
        Ok(HostResponse {
            status: StatusCode::OK,
            headers,
            body: reply.to_string().into(),
        })
    }
}

impl AiHost for Fixture {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        panic!("an endpoint request goes through its grant")
    }

    fn allows_generation(&self, _: &AiConfigSnapshot, _: &str) -> bool {
        !self.server().ungranted
    }

    fn send_generation<'a>(
        &'a self,
        _: &'a AiConfigSnapshot,
        endpoint: &'a str,
        has_key: bool,
        request: HostRequest,
    ) -> BoxFut<'a, Result<HostResponse, GenerationTransportError>> {
        assert_eq!(endpoint, "fixture");
        assert_eq!(has_key, request.headers.contains_key(AUTHORIZATION));
        Box::pin(async move {
            match self.answer(&request) {
                Ok(response) => Ok(response),
                Err(Fault::Connect) => Err(GenerationTransportError::Hop(TransportError::Connect(
                    PRIVATE.into(),
                ))),
                Err(Fault::Timeout) => Err(GenerationTransportError::Hop(TransportError::Timeout)),
                Err(Fault::Retired) => Err(GenerationTransportError::AuthorityRefused),
                Err(_) => std::future::pending().await,
            }
        })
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

/// Opens no sealed secret, and counts the tries.
struct Locked(Arc<Fixture>);

impl SecretSource for Locked {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        self.0.server().opened += 1;
        Box::pin(async { Err(SecretError::Undecryptable) })
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("a key is read from its own snapshot's binding")
    }
}

struct Rig {
    host: Arc<Fixture>,
    state: Arc<AiState>,
    config: watch::Sender<Option<Arc<AiConfigSnapshot>>>,
}

/// One endpoint named `fixture`. `extra` adds or replaces its settings.
fn snapshot(protocol: &str, model: &str, extra: &[(&str, &str)]) -> Arc<AiConfigSnapshot> {
    sealed_snapshot(protocol, model, extra, ["synthetic-fingerprint", "sealed"])
}

/// The key behind `LOCKED` has this fingerprint and these sealed bytes.
fn sealed_snapshot(
    protocol: &str,
    model: &str,
    extra: &[(&str, &str)],
    key: [&str; 2],
) -> Arc<AiConfigSnapshot> {
    Arc::new(configured(protocol, model, extra, key).unwrap())
}

fn configured(
    protocol: &str,
    model: &str,
    extra: &[(&str, &str)],
    [fingerprint, sealed]: [&str; 2],
) -> Result<AiConfigSnapshot, ConfigError> {
    let mut values = serde_json::Map::new();
    let own = [
        ("api_base", ORIGIN),
        ("model", model),
        ("protocol", protocol),
    ];
    for (name, value) in own.iter().chain(extra) {
        values.insert(
            format!("ai.generation.endpoints.fixture.{name}"),
            json!(value),
        );
    }
    let document = serde_json::from_value(json!({
        "desired_values": {},
        "active_values": values,
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
        "desired_bindings": {},
        "active_bindings": {"ai.generation.endpoints.fixture.api_key": {
            "reference": LOCKED,
            "fingerprint": fingerprint,
            "sealed": sealed,
        }},
    }))
    .unwrap();
    let active = ActiveState {
        revision: 1,
        document,
    };
    AiConfigSnapshot::from_active(active, "endpoint-prepare-fixture")
}

fn rig(protocol: &str, model: &str, extra: &[(&str, &str)]) -> Rig {
    let (config, receiver) = watch::channel(Some(snapshot(protocol, model, extra)));
    let host = Arc::new(Fixture::default());
    host.server().models = vec!["wanted", "other"];
    let state = AiState::new(receiver, Arc::new(Locked(host.clone())), host.clone());
    Rig {
        host,
        state,
        config,
    }
}

impl Rig {
    fn loaded(self, models: &[&str]) -> Self {
        self.host.server().loaded = models.iter().map(|&model| model.into()).collect();
        self
    }

    fn fault(self, part: &'static str, fault: Fault) -> Self {
        self.host.server().fault = Some((part, fault));
        self
    }

    async fn prepare(&self, model: &str) -> Result<PreparedEndpoint, &'static str> {
        prepare(&self.state, model)
            .await
            .map(|prepared| prepared.expect("an endpoint selector"))
    }

    async fn model(&self, model: &str) -> Result<String, &'static str> {
        self.prepare(model).await.map(|prepared| prepared.model)
    }

    fn log(&self) -> Vec<String> {
        self.host.server().log.clone()
    }
}

#[tokio::test]
async fn a_plain_model_is_no_endpoint() {
    let rig = rig("lmstudio", "wanted", &[]);
    for model in ["opus", "claude-opus", "qwen/endpoint:x"] {
        assert!(matches!(prepare(&rig.state, model).await, Ok(None)));
    }
    for model in ["-p", "a\nb"] {
        assert!(matches!(prepare(&rig.state, model).await, Err(MODEL_NAME)));
    }
    assert!(rig.log().is_empty());
}

#[tokio::test]
async fn a_refused_selection_sends_no_request() {
    let chat = "chat-completions";
    let cases = [
        ("local", "wanted", chat, REMOVED),
        ("local:fixture", "wanted", chat, REMOVED),
        ("endpoint:", "wanted", chat, SELECTOR),
        ("endpoint:fixture/", "wanted", chat, SELECTOR),
        ("endpoint:absent", "wanted", chat, UNKNOWN),
        ("endpoint:fixture", "wanted", "responses", RESPONSES),
        ("endpoint:fixture", "auto", chat, GENERIC_AUTO),
    ];
    for (selector, model, wire_api, text) in cases {
        let rig = rig("openai-compatible", model, &[("wire_api", wire_api)]);
        assert_eq!(rig.model(selector).await, Err(text), "{selector} {model}");
        assert!(rig.log().is_empty(), "{selector}");
    }
    for protocol in PROTOCOLS {
        // The configuration refuses these addresses before any chat can select them.
        for address in [
            "http://user:password@127.0.0.1:9123",
            "http://user@127.0.0.1:9123",
        ] {
            let extra = [("api_base", address)];
            let refused = configured(protocol, "wanted", &extra, ["", ""]);
            let Err(ConfigError::Invalid(violations)) = refused else {
                panic!("{protocol} accepts an address with credentials");
            };
            assert_eq!(
                violations,
                [ConfigViolation {
                    key: "ai.generation.endpoints.fixture.api_base".into(),
                    message: "api_base must not embed credentials; use api_key or $secret:NAME"
                        .into(),
                }]
            );
        }
        let ungranted = self::rig(protocol, "wanted", &[]);
        ungranted.host.server().ungranted = true;
        assert_eq!(
            ungranted.model("endpoint:fixture").await,
            Err(ADDRESS),
            "{protocol}"
        );
        assert!(ungranted.log().is_empty());
    }
}

#[tokio::test]
async fn only_the_checked_address_is_passed_on() {
    for protocol in PROTOCOLS {
        for tail in ["?key=synthetic", "#synthetic", "?", "#"] {
            let base = format!("{ORIGIN}/v1{tail}");
            let rig = rig(protocol, "wanted", &[("api_base", &base)]);
            assert_eq!(rig.model("endpoint:fixture").await, Err(ADDRESS), "{tail}");
            assert!(rig.log().is_empty(), "{protocol} {tail}");
        }
        // The URL parser drops the tab, so the raw text would name another address.
        let base = format!("  {ORIGIN}/\tv1/ ");
        let rig = rig(protocol, "wanted", &[("api_base", &base)]);
        let prepared = rig.prepare("endpoint:fixture").await.unwrap();
        assert_eq!(prepared.api_base, format!("{ORIGIN}/v1"), "{protocol}");
        for (url, _) in &rig.host.server().seen {
            assert!(url.starts_with(ORIGIN) && !url.contains('\t'), "{protocol}");
        }
    }
}

#[tokio::test]
async fn a_model_name_that_reads_as_an_option_is_refused() {
    let bad = ["-p", "--settings", "a\nb", "a\u{7f}"];
    for protocol in PROTOCOLS {
        for name in bad {
            let rig = rig(protocol, name, &[]);
            assert_eq!(rig.model("endpoint:fixture").await, Err(MODEL_NAME));
            assert!(rig.log().is_empty(), "{protocol} {name:?}");
        }
    }
    // Here the server gives the name.
    for protocol in ["vllm", "lmstudio", "ollama"] {
        for name in bad {
            let rig = rig(protocol, "auto", &[]).loaded(&[name]);
            rig.host.server().models = vec![name];
            assert_eq!(
                rig.model("endpoint:fixture").await,
                Err(MODEL_NAME),
                "{protocol} {name:?}"
            );
            assert_eq!(rig.log().len(), 1, "only the list is read");
        }
    }
}

#[tokio::test]
async fn a_generic_endpoint_gets_no_request() {
    let base = format!("{ORIGIN}/v1");
    let rig = rig("openai-compatible", "wanted", &[("api_base", &base)]);
    let prepared = rig.prepare("endpoint:fixture").await.unwrap();
    assert_eq!(prepared.model, "wanted");
    assert_eq!(prepared.api_base, base);
    assert!(prepared.key.is_none());
    assert!(rig.log().is_empty());
}

#[tokio::test]
async fn the_selector_decides_the_model() {
    let rig = rig("openai-compatible", "wanted", &[]);
    for (selector, model) in [
        ("endpoint:fixture", "wanted"),
        ("endpoint:fixture/other", "other"),
        ("endpoint:fixture/org/model", "org/model"),
        // Generation calls replace such a name by the endpoint's model; a chat does not.
        ("endpoint:fixture/opus", "opus"),
    ] {
        assert_eq!(rig.model(selector).await.as_deref(), Ok(model));
    }
}

#[tokio::test]
async fn a_path_before_the_version_is_kept() {
    let base = format!("{ORIGIN}/team/v1/");
    let rig = rig("vllm", "wanted", &[("api_base", &base)]);
    assert_eq!(rig.model("endpoint:fixture").await.as_deref(), Ok("wanted"));
    assert_eq!(rig.log(), ["GET /team/v1/models"]);
}

#[tokio::test]
async fn vllm_serves_the_model_or_refuses() {
    let cases: [(&str, &[&'static str], Result<&str, &str>); 5] = [
        ("wanted", &["other", "wanted"], Ok("wanted")),
        ("wanted", &["other"], Err(NOT_SERVED)),
        ("auto", &["only"], Ok("only")),
        ("auto", &[], Err(NOT_ONE_SERVED)),
        ("auto", &["one", "two"], Err(NOT_ONE_SERVED)),
    ];
    for (model, served, expected) in cases {
        let rig = rig("vllm", model, &[]);
        rig.host.server().models = served.to_vec();
        let answer = rig.model("endpoint:fixture").await;
        assert_eq!(answer.as_deref().map_err(|text| *text), expected);
        assert_eq!(rig.log(), ["GET /v1/models"]);
    }
}

/// The requests that list, unload `other` and load `wanted`.
fn swap(protocol: &str) -> [&'static str; 3] {
    match protocol {
        "lmstudio" => [
            "GET /api/v1/models",
            "POST /api/v1/models/unload other",
            "POST /api/v1/models/load wanted",
        ],
        _ => [
            "GET /api/ps",
            "POST /api/chat other 0",
            "POST /api/chat wanted -1",
        ],
    }
}

#[tokio::test]
async fn a_local_server_loads_only_what_is_missing() {
    for protocol in ["lmstudio", "ollama"] {
        let [list, unload, load] = swap(protocol);
        let cases: [(&[&str], &[&str]); 3] = [
            (&["other", "wanted"], &[list]),
            (&["other"], &[list, unload, load]),
            (&[], &[list, load]),
        ];
        for (loaded, requests) in cases {
            let rig = rig(protocol, "wanted", &[]).loaded(loaded);
            assert_eq!(rig.model("endpoint:fixture").await.as_deref(), Ok("wanted"));
            assert_eq!(rig.log(), requests, "{protocol} {loaded:?}");
        }
    }
}

#[tokio::test]
async fn a_refused_unload_goes_on_and_a_refused_load_fails() {
    let refused = Fault::Status(StatusCode::INTERNAL_SERVER_ERROR);
    for protocol in ["lmstudio", "ollama"] {
        let requests = swap(protocol);
        let [_, unload, load] = requests;
        for (part, expected) in [(unload, Ok("wanted")), (load, Err(REJECTED))] {
            let rig = rig(protocol, "wanted", &[])
                .loaded(&["other"])
                .fault(part, refused);
            let answer = rig.model("endpoint:fixture").await;
            assert_eq!(answer.as_deref().map_err(|text| *text), expected, "{part}");
            assert_eq!(rig.log(), requests, "{part}");
        }
    }
}

/// Python goes on after a refused unload only. Without an answer it ends the preparation.
#[tokio::test]
async fn an_unload_without_an_answer_loads_nothing() {
    for protocol in ["lmstudio", "ollama"] {
        let [list, unload, _] = swap(protocol);
        for fault in [Fault::Connect, Fault::Timeout, Fault::Retired] {
            let rig = rig(protocol, "wanted", &[])
                .loaded(&["other"])
                .fault(unload, fault);
            assert_eq!(rig.model("endpoint:fixture").await, Err(UNREACHABLE));
            assert_eq!(rig.log(), [list, unload]);
        }
    }
}

#[tokio::test]
async fn lm_studio_knows_a_model_by_each_of_its_names() {
    let catalogue = |instances: Value| {
        json!({"models": [
            {"key": "other", "loaded_instances": [{"id": "other:1"}, {"id": "other:2"}]},
            {
                "key": "org/model",
                "display_name": "The Model",
                "selected_variant": "org/model@q4",
                "variants": ["org/model@q6", "org/model@q8"],
                "loaded_instances": instances,
            },
        ]})
    };
    let names = ["org/model", "The Model", "org/model@q4", "org/model@q8"];
    let list = "GET /api/v1/models";
    for name in names.into_iter().chain(["org/model:2"]) {
        let rig = rig("lmstudio", name, &[]);
        rig.host.server().catalogue = Some(catalogue(json!([{"id": "org/model:2"}])));
        assert_eq!(rig.model("endpoint:fixture").await.as_deref(), Ok(name));
        assert_eq!(rig.log(), [list], "{name} is loaded");
    }
    for name in names {
        let rig = rig("lmstudio", name, &[]);
        rig.host.server().catalogue = Some(catalogue(json!([])));
        assert_eq!(rig.model("endpoint:fixture").await.as_deref(), Ok(name));
        // An unload names the instance, a load the model's key.
        let requests = [
            list,
            "POST /api/v1/models/unload other:1",
            "POST /api/v1/models/unload other:2",
            "POST /api/v1/models/load org/model",
        ];
        assert_eq!(rig.log(), requests, "{name}");
    }
}

#[tokio::test]
async fn auto_takes_the_first_loaded_model_and_loads_none() {
    for protocol in ["lmstudio", "ollama"] {
        let [list, ..] = swap(protocol);
        for (loaded, expected) in [
            (vec!["other"], Ok("other")),
            (Vec::new(), Err(NOTHING_LOADED)),
        ] {
            let rig = rig(protocol, "auto", &[]).loaded(&loaded);
            let answer = rig.model("endpoint:fixture").await;
            assert_eq!(answer.as_deref().map_err(|text| *text), expected);
            assert_eq!(rig.log(), [list]);
        }
    }
}

#[tokio::test]
async fn a_failed_list_gives_a_fixed_text() {
    for protocol in ["vllm", "lmstudio", "ollama"] {
        for (fault, text) in [
            (Fault::Status(StatusCode::UNAUTHORIZED), REJECTED),
            (Fault::Redirect, REJECTED),
            (Fault::Body(PRIVATE), CATALOGUE),
            (Fault::Connect, UNREACHABLE),
            (Fault::Timeout, UNREACHABLE),
            // The configuration changed while the request ran.
            (Fault::Retired, UNREACHABLE),
        ] {
            let rig = rig(protocol, "wanted", &[("api_key", KEY)]).fault("GET", fault);
            assert_eq!(
                rig.model("endpoint:fixture").await,
                Err(text),
                "{protocol} {text}"
            );
            assert_eq!(rig.log().len(), 1, "nothing follows a failed list");
        }
    }
    let rig = rig("lmstudio", "wanted", &[]).fault("GET", Fault::Body("{}"));
    assert_eq!(rig.model("endpoint:fixture").await, Err(CATALOGUE));
}

#[tokio::test]
async fn a_configuration_change_ends_a_load() {
    for protocol in ["lmstudio", "ollama"] {
        let [_, _, load] = swap(protocol);
        let rig = rig(protocol, "wanted", &[]).fault(load, Fault::Retired);
        assert_eq!(rig.model("endpoint:fixture").await, Err(UNREACHABLE));
    }
}

#[tokio::test(start_paused = true)]
async fn a_response_that_never_ends_is_cut_off() {
    let cases = [
        ("vllm", "GET", 10),
        ("lmstudio", "GET", 15),
        ("lmstudio", "/unload", 30),
        ("lmstudio", "/load", 300),
        ("ollama", "GET", 10),
        ("ollama", " 0", 300),
        ("ollama", " -1", 300),
    ];
    for (protocol, part, seconds) in cases {
        let rig = rig(protocol, "wanted", &[])
            .loaded(&["other"])
            .fault(part, Fault::Hang);
        let started = Instant::now();
        let call = tokio::time::timeout(
            Duration::from_secs(seconds + 1),
            rig.model("endpoint:fixture"),
        );
        assert_eq!(
            call.await.expect("the total limit ends the request"),
            Err(UNREACHABLE),
            "{protocol} {part}"
        );
        assert_eq!(started.elapsed().as_secs(), seconds, "{protocol} {part}");
        assert!(rig.log().last().unwrap().contains(part), "nothing follows");
    }
}

/// Only an endpoint without a configured key may go on without one.
#[tokio::test]
async fn a_configured_key_that_cannot_be_read_sends_no_request() {
    for protocol in PROTOCOLS {
        for (key, opened) in [(LOCKED, 1), (LOST, 0)] {
            let rig = rig(protocol, "wanted", &[("api_key", key)]);
            assert_eq!(
                rig.model("endpoint:fixture").await,
                Err(CREDENTIAL),
                "{protocol} {key}"
            );
            assert!(rig.log().is_empty(), "{protocol} {key}");
            assert_eq!(rig.host.server().opened, opened, "{protocol} {key}");
        }
    }
}

#[tokio::test]
async fn a_change_during_a_request_never_mixes_two_configurations() {
    let own = [("api_key", KEY)];
    for protocol in ["vllm", "lmstudio", "ollama"] {
        let unchanged = rig(protocol, "wanted", &own);
        let expected = unchanged.prepare("endpoint:fixture").await.unwrap();

        let rig = rig(protocol, "wanted", &own).loaded(&["other"]);
        let config = rig.config.clone();
        let other = [("api_base", MOVED), ("api_key", OTHER_KEY)];
        let next = snapshot(protocol, "wanted", &other);
        rig.host.server().during = Some(Box::new(move || {
            config.send_replace(Some(next));
        }));
        let prepared = rig.prepare("endpoint:fixture").await.unwrap();
        assert_eq!(prepared.api_base, expected.api_base);
        assert_eq!(prepared.key.as_deref(), Some(KEY));
        assert!(prepared.identity == expected.identity, "{protocol}");
        for (url, auth) in &rig.host.server().seen {
            assert!(url.starts_with(ORIGIN));
            assert!(!auth.as_deref().unwrap_or_default().contains(OTHER_KEY));
        }
    }
}

#[tokio::test]
async fn the_key_goes_only_to_its_endpoint() {
    let expected = format!("Bearer {KEY}");
    for protocol in ["vllm", "lmstudio", "ollama"] {
        let rig = rig(protocol, "wanted", &[("api_key", KEY)]).loaded(&["other"]);
        let prepared = rig.prepare("endpoint:fixture").await.unwrap();
        assert_eq!(prepared.key.as_deref(), Some(KEY));
        for (url, auth) in &rig.host.server().seen {
            assert!(url.starts_with(ORIGIN));
            // Python sends no key to Ollama's own interface.
            let wanted = (protocol != "ollama").then_some(expected.as_str());
            assert_eq!(auth.as_deref(), wanted, "{protocol}");
        }
    }
}

#[tokio::test]
async fn debug_shows_no_address_key_or_identity() {
    let rig = rig("openai-compatible", "wanted", &[("api_key", KEY)]);
    let prepared = rig.prepare("endpoint:fixture").await.unwrap();
    let text = format!("{prepared:?} {:?}", prepared.identity);
    assert!(text.contains("wanted"));
    assert!(!text.contains(KEY) && !text.contains("127.0.0.1"));
    assert!(!text.contains(&prepared.identity.0.to_string()));
}

#[tokio::test]
async fn the_identity_follows_the_address_and_the_key() {
    let cases: [&[(&str, &str)]; 4] = [
        &[],
        &[("api_base", MOVED)],
        &[("api_key", KEY)],
        &[("api_key", OTHER_KEY)],
    ];
    let mut seen = Vec::new();
    for extra in cases {
        let mut identities = Vec::new();
        for selector in ["endpoint:fixture", "endpoint:fixture/other"] {
            let rig = rig("openai-compatible", "wanted", extra);
            identities.push(rig.prepare(selector).await.unwrap().identity);
        }
        assert!(identities[0] == identities[1], "the model does not count");
        assert!(!seen.contains(&identities[0]), "{extra:?}");
        seen.push(identities.remove(0));
    }
}

/// Asked at the start of every turn, so it must neither open a key nor ask a server.
#[tokio::test]
async fn the_current_identity_shows_every_change_of_an_endpoint() {
    const CHAT: &str = "endpoint:fixture/wanted";
    let own = [("api_key", KEY)];
    let rig = rig("vllm", "wanted", &own);
    let prepared = rig.prepare(CHAT).await.unwrap().identity;
    let requests = rig.log().len();
    let now = || current_identity(&rig.state, CHAT);
    assert!(now().as_ref() == Some(&prepared));

    let changes: [(&str, &[(&str, &str)]); 4] = [
        ("vllm", &[("api_key", KEY), ("api_base", MOVED)]),
        ("vllm", &[("api_key", OTHER_KEY)]),
        ("vllm", &[]),
        ("lmstudio", &own),
    ];
    for (protocol, extra) in changes {
        rig.config
            .send_replace(Some(snapshot(protocol, "wanted", extra)));
        let changed = now().expect("still configured");
        assert!(changed != prepared, "{protocol} {}", extra.len());
    }

    // Only this protocol has a second wire API.
    let [chat, responses] = ["chat-completions", "responses"].map(|wire_api| {
        let extra = [("api_key", KEY), ("wire_api", wire_api)];
        let next = snapshot("openai-compatible", "wanted", &extra);
        rig.config.send_replace(Some(next));
        now().expect("still configured")
    });
    assert!(chat != responses, "wire_api");

    // Another model as the endpoint's default is no change for a running chat.
    rig.config
        .send_replace(Some(snapshot("vllm", "other", &own)));
    assert!(now().as_ref() == Some(&prepared));
    rig.host.server().ungranted = true;
    assert!(now().is_none(), "forbidden");
    rig.host.server().ungranted = false;
    assert!(current_identity(&rig.state, "endpoint:absent").is_none());
    rig.config.send_replace(None);
    assert!(now().is_none(), "no configuration");
    assert_eq!(rig.log().len(), requests, "no server is asked");
}

#[tokio::test]
async fn only_a_rotated_secret_key_changes_the_identity() {
    let own = [("api_key", LOCKED)];
    let rig = rig("vllm", "wanted", &own);
    let now = || current_identity(&rig.state, "endpoint:fixture").expect("configured");
    let publish = |binding| {
        let next = sealed_snapshot("vllm", "wanted", &own, binding);
        rig.config.send_replace(Some(next));
    };
    let first = now();
    // Every publication seals the same key again.
    publish(["synthetic-fingerprint", "sealed-again"]);
    assert!(now() == first);
    publish(["other-fingerprint", "sealed-again"]);
    assert!(now() != first);
    assert_eq!(rig.host.server().opened, 0, "no key is opened");
}
