//! Credential handling and refusals of local-provider readiness and recovery: only a
//! loopback endpoint on the provider's default port starts a process, no reason or log text
//! carries a key, URL part or command output, and keys reach only the configured endpoint.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use bytes::Bytes;
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, EmbeddingBinding, SecretSource};
use gobby_ai::handlers::handlers;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::readiness::{Readiness, ensure_ready};
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Value, json};
use tokio::sync::watch;
use tower_service::Service;

const DEPLOYMENT: &str = "readiness-credential-fixture";
const KEY_NAME: &str = "ai.embeddings.api_key";
const KEY_REF: &str = "$secret:readiness-credential-fixture";
const SEAL: &str = "fixture-seal";
const KEY: &str = "fixture-key-sentinel";
const PROVIDER_TEXT: &str = "fixture-provider-sentinel";
const QUERY: &str = "fixture-query-sentinel";
const FRAGMENT: &str = "fixture-fragment-sentinel";
const STDERR: &str = "fixture-stderr-sentinel";
const LMS: &str = "http://127.0.0.1:1234/v1";
const OLLAMA: &str = "http://localhost:11434/v1";
const REMOTE: &str = "http://10.0.0.5:1234/v1";
const MODEL: &str = "synthetic-embed";
const PULL: &str = "model synthetic-embed not found, try pulling it first";
// The recorded LM Studio identifier loaded for a model without its own LM Studio id.
const LMS_LOAD_ID: &str = "qwen/qwen3-embedding-0.6b@q8_0";

type Reply = Result<(StatusCode, HeaderMap, Bytes), TransportError>;
type Scripted = Box<dyn Fn() -> Reply + Send>;
type Command = Result<CommandOutput, CommandError>;

struct Secrets;

impl SecretSource for Secrets {
    fn open_sealed<'a>(
        &'a self,
        sealed: &'a str,
        aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        assert_eq!(sealed, SEAL);
        assert_eq!(
            aad,
            format!("config-binding:{DEPLOYMENT}:{KEY_NAME}:fp-fixture").as_bytes()
        );
        Box::pin(async { Ok(KEY.as_bytes().to_vec()) })
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("a key resolves only through its sealed binding")
    }
}

#[derive(Clone, Debug)]
struct Call {
    method: Method,
    url: String,
    authorization: Option<String>,
}

/// HTTP replies repeat the last scripted one; commands follow their script strictly. Every
/// tool is on PATH, so a refusal can come only from the endpoint and error checks.
struct Host {
    http: Mutex<VecDeque<Scripted>>,
    commands: Mutex<VecDeque<Command>>,
    calls: Mutex<Vec<Call>>,
    runs: Mutex<Vec<Vec<String>>>,
    lookups: AtomicUsize,
}

impl Host {
    fn new(http: Vec<Scripted>, commands: Vec<Command>) -> Arc<Self> {
        Arc::new(Self {
            http: Mutex::new(http.into()),
            commands: Mutex::new(commands.into()),
            calls: Mutex::default(),
            runs: Mutex::default(),
            lookups: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn runs(&self) -> Vec<Vec<String>> {
        self.runs.lock().unwrap().clone()
    }

    fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }
}

impl AiHost for Host {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        self.calls.lock().unwrap().push(Call {
            method: request.method.clone(),
            url: request.url.clone(),
            authorization: request
                .headers
                .get(header::AUTHORIZATION)
                .map(|value| value.to_str().unwrap().to_owned()),
        });
        let reply = {
            let mut script = self.http.lock().unwrap();
            let reply = script.front().expect("scripted reply")();
            if script.len() > 1 {
                script.pop_front();
            }
            reply
        };
        Box::pin(async move {
            reply.map(|(status, headers, body)| HostResponse {
                status,
                headers,
                body,
            })
        })
    }

    fn run(&self, argv: &[&str], _: Duration) -> BoxFut<'_, Command> {
        self.runs
            .lock()
            .unwrap()
            .push(argv.iter().map(|arg| (*arg).to_owned()).collect());
        let result = self
            .commands
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected command");
        Box::pin(async move { result })
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        Some(PathBuf::from(format!("/fixture/bin/{name}")))
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

fn json_reply(status: StatusCode, body: Value) -> Scripted {
    Box::new(move || {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        Ok((status, headers, Bytes::from(body.to_string())))
    })
}

fn vector() -> Scripted {
    json_reply(
        StatusCode::OK,
        json!({"object": "list", "data": [{"index": 0, "embedding": [0.25, 0.5]}]}),
    )
}

fn models() -> Scripted {
    json_reply(StatusCode::OK, json!({"object": "list", "data": []}))
}

fn provider(status: StatusCode, message: &str) -> Scripted {
    json_reply(
        status,
        json!({"error": {"message": format!("{message} {PROVIDER_TEXT} {KEY}")}}),
    )
}

fn no_connection() -> Scripted {
    Box::new(|| Err(TransportError::Connect(format!("{PROVIDER_TEXT} {KEY}"))))
}

fn redirect(location: &'static str) -> Scripted {
    Box::new(move || {
        let mut headers = HeaderMap::new();
        headers.insert(header::LOCATION, HeaderValue::from_static(location));
        Ok((StatusCode::FOUND, headers, Bytes::new()))
    })
}

fn output(code: i32, stdout: &str, stderr: &str) -> Command {
    Ok(CommandOutput {
        code: Some(code),
        stdout: stdout.into(),
        stderr: stderr.into(),
    })
}

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

fn state(api_base: &str, sealed_key: bool, host: Arc<Host>) -> Arc<AiState> {
    let mut values = json!({
        "ai.embeddings.api_base": api_base,
        "ai.embeddings.model": MODEL,
        "ai.embeddings.dim": 2,
    });
    let mut bindings = json!({});
    if sealed_key {
        values[KEY_NAME] = json!(KEY_REF);
        bindings = json!({
            (KEY_NAME): {"reference": KEY_REF, "fingerprint": "fp-fixture", "sealed": SEAL}
        });
    }
    let snapshot = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document: serde_json::from_value(json!({
                "desired_values": {}, "active_values": values, "desired_overrides": {},
                "pending_restart_keys": [], "failed_live_keys": {},
                "desired_bindings": {}, "active_bindings": bindings,
            }))
            .expect("fixture active state"),
        },
        DEPLOYMENT,
    )
    .expect("valid synthetic embedding config");
    // A watch receiver keeps the last value after its sender is dropped.
    let (_, rx) = watch::channel(Some(Arc::new(snapshot)));
    AiState::new(rx, Arc::new(Secrets), host)
}

fn binding(api_base: &str) -> EmbeddingBinding {
    EmbeddingBinding {
        model: MODEL.into(),
        api_base: Some(api_base.into()),
        api_key: Some(KEY.into()),
        dim: 2,
        query_prefix: None,
    }
}

const OPTION_MODEL_WAIVER: &str = "ai.embeddings.local-recovery.option-like-model";

/// D48 form: the lane's copy of the waiver entries its cases cite. The entries move to
/// docs/contracts/parity-waivers.json in the activation commit of their surface (D84).
fn assert_waived(id: &str) {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/ai_1a/waivers.json")).expect("waivers");
    let cited = fixture["waivers"]
        .as_array()
        .expect("waiver entries")
        .iter()
        .any(|entry| entry["id"] == id);
    assert!(cited, "no lane waiver {id}");
}

async fn embed(state: Arc<AiState>, body: Value) -> (StatusCode, Value) {
    let mut router = handlers(state);
    let request = Request::post("/api/embeddings")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = Service::call(&mut router, request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert_clean(&text, "reply");
    (status, serde_json::from_str(&text).unwrap())
}

fn assert_clean(text: &str, context: &str) {
    for sentinel in [KEY, SEAL, PROVIDER_TEXT, QUERY, FRAGMENT, STDERR] {
        assert!(!text.contains(sentinel), "{context}: published {sentinel}");
    }
}

fn assert_readiness_clean(readiness: &Readiness, context: &str) {
    for text in [&readiness.reason, &readiness.log_detail]
        .into_iter()
        .flatten()
    {
        assert_clean(text, context);
    }
}

#[tokio::test(start_paused = true)]
async fn local_actions_refuse_remote_and_wrong_port_endpoints() {
    let connection = "Embedding generation failed: Connection error.";
    let not_found = "Model not found: Error code: 404";
    let bad_request = "Embedding generation failed: Error code: 400";
    let pull = || provider(StatusCode::NOT_FOUND, PULL);
    let no_models = || provider(StatusCode::BAD_REQUEST, "No models loaded");
    // Only `localhost` or a literal loopback IP on 1234 (LM Studio) or 11434 (Ollama) is
    // local, and only the matching provider error asks for a reload.
    let refused: [(&str, Scripted, &str, &str); 11] = [
        (REMOTE, no_connection(), connection, "remote LM Studio port"),
        (
            "http://127.0.0.1:1235/v1",
            no_connection(),
            connection,
            "loopback wrong port",
        ),
        (
            "http://localhost.evil.example:1234/v1",
            no_connection(),
            connection,
            "lookalike host",
        ),
        (
            "http://0.0.0.0:1234/v1",
            no_connection(),
            connection,
            "unspecified address",
        ),
        (
            "http://10.0.0.5:11434/v1",
            pull(),
            not_found,
            "remote Ollama port",
        ),
        (
            "http://127.0.0.1:11435/v1",
            pull(),
            not_found,
            "Ollama wrong port",
        ),
        (LMS, pull(), not_found, "pull text from a non-Ollama port"),
        (
            OLLAMA,
            provider(StatusCode::NOT_FOUND, "model is gone"),
            not_found,
            "non-matching 404",
        ),
        (
            LMS,
            provider(StatusCode::BAD_REQUEST, "ordinary"),
            bad_request,
            "non-matching 400",
        ),
        (REMOTE, no_models(), bad_request, "remote no-models reload"),
        (
            "http://10.0.0.5:11434/v1",
            no_models(),
            bad_request,
            "remote Ollama no-models",
        ),
    ];
    for (api_base, reply, detail, context) in refused {
        let host = Host::new(vec![reply], vec![]);
        let (status, body) = embed(
            state(api_base, true, host.clone()),
            json!({"input": "synthetic refusal"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{context}: {body}");
        assert_eq!(body, json!({"detail": detail}), "{context}");
        assert!(host.runs().is_empty(), "{context}: started a process");
        assert_eq!(host.lookups(), 0, "{context}: searched PATH");
        for call in host.calls() {
            assert!(
                call.url.starts_with(api_base),
                "{context}: left the endpoint"
            );
        }
    }

    // A request model that reads as an option never reaches a command line. Python passes
    // it to `ollama pull`; the divergence is the lane's D48 waiver.
    assert_waived(OPTION_MODEL_WAIVER);
    let host = Host::new(vec![pull()], vec![]);
    let (status, body) = embed(
        state(OLLAMA, true, host.clone()),
        json!({"input": "synthetic refusal", "model": "--insecure"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "option-like model: {body}");
    assert_eq!(body, json!({"detail": not_found}), "option-like model");
    assert!(
        host.runs().is_empty(),
        "option-like model: started a process"
    );

    // Positive controls: a local endpoint with the matching error does reload.
    let host = Host::new(
        vec![no_models(), vector()],
        vec![output(0, "", ""), output(0, "loaded", "")],
    );
    let (status, body) = embed(
        state(LMS, true, host.clone()),
        json!({"input": "synthetic local reload"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "LM Studio control: {body}");
    assert_eq!(
        host.runs(),
        [
            argv(&["lms", "ps"]),
            argv(&["lms", "load", LMS_LOAD_ID, "-y"])
        ]
    );
    let host = Host::new(vec![no_models(), vector()], vec![output(0, "", "")]);
    let (status, body) = embed(
        state(OLLAMA, true, host.clone()),
        json!({"input": "synthetic local reload"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "Ollama control: {body}");
    assert_eq!(host.runs(), [argv(&["ollama", "pull", MODEL])]);
}

#[tokio::test(start_paused = true)]
async fn readiness_keeps_the_key_on_the_configured_base() {
    // Connection recovery with a sealed key: the status command, the models probe, the
    // health embedding and the retry all go to the configured base, each with the key.
    let recovery = || {
        vec![
            no_connection(),
            no_connection(),
            no_connection(),
            models(),
            vector(),
            vector(),
        ]
    };
    let host = Host::new(recovery(), vec![output(0, "running", "")]);
    let (status, body) = embed(
        state(LMS, true, host.clone()),
        json!({"input": "synthetic keyed recovery"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(host.runs(), [argv(&["lms", "server", "status"])]);
    let calls = host.calls();
    let methods: Vec<_> = calls.iter().map(|call| call.method.clone()).collect();
    assert_eq!(
        methods,
        [
            Method::POST,
            Method::POST,
            Method::POST,
            Method::GET,
            Method::POST,
            Method::POST
        ]
    );
    let bearer = format!("Bearer {KEY}");
    for call in &calls {
        assert!(
            call.url.starts_with(&format!("{LMS}/")),
            "{call:?} left the base"
        );
        assert_eq!(call.authorization.as_deref(), Some(bearer.as_str()));
    }
    assert!(calls[3].url.starts_with(&format!("{LMS}/models")));

    // Without a key the probe sends no Authorization; the SDK calls send its placeholder.
    let host = Host::new(recovery(), vec![output(0, "running", "")]);
    let (status, body) = embed(
        state(LMS, false, host.clone()),
        json!({"input": "synthetic unkeyed recovery"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for call in host.calls() {
        let expected = (call.method == Method::POST).then_some("Bearer unused");
        assert_eq!(call.authorization.as_deref(), expected, "{call:?}");
    }

    // The probe follows no redirect: a redirect elsewhere is not ready, and the pass times
    // out with the display form of the base in its reason (S4 row 18).
    let keyed = format!("{LMS}?{QUERY}#{FRAGMENT}");
    let host = Host::new(
        vec![redirect("http://127.0.0.2:9/v1/models")],
        vec![output(0, "running", "")],
    );
    let readiness = ensure_ready(&state(&keyed, true, host.clone()), &binding(&keyed)).await;
    assert!(!readiness.healthy);
    assert_eq!(
        readiness.reason.as_deref(),
        Some("LM Studio readiness timed out at http://127.0.0.1:1234/v1")
    );
    assert_readiness_clean(&readiness, "readiness timeout");
    let calls = host.calls();
    assert!(calls.len() > 1, "the probe polls until its deadline");
    for call in calls {
        assert_eq!(call.method, Method::GET);
        assert!(
            call.url.starts_with("http://127.0.0.1:1234/"),
            "{call:?} followed a redirect"
        );
        assert_eq!(call.authorization.as_deref(), Some(bearer.as_str()));
    }
}

#[tokio::test(start_paused = true)]
async fn readiness_reasons_drop_command_output() {
    // S4 row 17: a command failure names only its kind or exit code.
    let leaked = format!("{STDERR} {KEY} {LMS}?{QUERY}");
    let cases: [(Vec<Command>, &str); 5] = [
        (
            vec![Err(CommandError::Timeout)],
            "LM Studio server status failed: timed out",
        ),
        (
            vec![Err(CommandError::NotFound)],
            "LM Studio server status failed: not found",
        ),
        (
            vec![Err(CommandError::Other(leaked.clone()))],
            "LM Studio server status failed: could not run",
        ),
        (
            vec![
                output(1, "stopped", ""),
                Err(CommandError::Other(leaked.clone())),
            ],
            "LM Studio server start failed: could not run",
        ),
        (
            vec![output(1, "stopped", ""), output(3, &leaked, &leaked)],
            "LM Studio server start failed: exit 3",
        ),
    ];
    for (commands, reason) in cases {
        let host = Host::new(vec![models()], commands);
        let readiness = ensure_ready(&state(LMS, true, host.clone()), &binding(LMS)).await;
        assert!(!readiness.healthy, "{reason}");
        assert_eq!(readiness.reason.as_deref(), Some(reason));
        assert_readiness_clean(&readiness, reason);
        assert!(
            host.calls().is_empty(),
            "{reason}: probed after a failed command"
        );
    }

    // S4 row 18: the final health check names the display form of the base.
    let keyed = format!("{LMS}?{QUERY}#{FRAGMENT}");
    let host = Host::new(
        vec![models(), provider(StatusCode::BAD_REQUEST, "ordinary")],
        vec![
            output(0, "running", ""),
            output(0, "", ""),
            output(0, "loaded", ""),
        ],
    );
    let readiness = ensure_ready(&state(&keyed, true, host.clone()), &binding(&keyed)).await;
    assert!(!readiness.healthy);
    assert_eq!(
        readiness.reason.as_deref(),
        Some("LM Studio final health check failed at http://127.0.0.1:1234/v1")
    );
    assert_readiness_clean(&readiness, "final health check");
    assert_eq!(
        host.runs(),
        [
            argv(&["lms", "server", "status"]),
            argv(&["lms", "ps"]),
            argv(&["lms", "load", LMS_LOAD_ID, "-y"]),
        ]
    );

    // A remote endpoint runs only the health check: no command and no PATH search.
    let host = Host::new(vec![no_connection()], vec![]);
    let readiness = ensure_ready(&state(REMOTE, true, host.clone()), &binding(REMOTE)).await;
    assert!(!readiness.healthy);
    assert_readiness_clean(&readiness, "remote readiness");
    assert!(host.runs().is_empty());
    assert_eq!(host.lookups(), 0);
    assert!(
        !host.calls().is_empty(),
        "the health check reaches the endpoint"
    );
    assert!(host.calls().iter().all(|call| call.url.starts_with(REMOTE)));
}
