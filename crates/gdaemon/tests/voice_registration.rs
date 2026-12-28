//! Voice family registration and the external Crane speech contract.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::request::Builder;
use axum::http::{Method, Request, Response, StatusCode};
use base64::Engine;
use bytes::Bytes;
use futures_util::stream;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::lifecycle::start_families;
use gobby_core::family::{
    ConfigEpoch, ConfigEpochPublisher, ContextParts, Extensions, FamilyContext, config_channel,
};
use gobby_core::grant::presentation::sign_grant;
use gobby_core::grant::{
    AiCapability, EXPECTED_API_CONTRACT, FalkorCapability, GRANT_VERSION, GrantBundle,
    GrantCapabilities, GrantDeployment, GrantPrincipal, PostgresCapability, PrincipalKind,
    QdrantCapability, encode_grant_header, expected_schema_identity,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::agent::LookupError;
use gobby_daemon::front_door::admission::grant::{GrantContext, GrantService, GrantTable};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::{BackendState, SERVED_BY_HEADER};
use gobby_daemon::front_door::registry::{FAMILIES, activation_plan};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_voice::VoiceStatusSnapshot;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

#[path = "voice_registration/http.rs"]
mod http;

const VOICE: &str = "voice";
const STATUS_PATH: &str = "/api/voice/status";
const PROXY_RESPONSE: &str = "python voice status";
const STATUS_DEPLOYMENT: &str = "deploytoken00001";
const STATUS_EPOCH: i64 = 3;
const STATUS_SIGNING_SECRET: &str = "fixture-voice-status-grant-signing-secret";
const STATUS_MACHINE: &str = "4c000000-0000-4000-8000-000000000001";
const STATUS_PROJECT: &str = "4b000000-0000-4000-8000-000000000001";
type Seen = (Method, String);

fn voice_families() -> Vec<&'static dyn RouteFamily<FrontDoorState>> {
    FAMILIES
        .iter()
        .copied()
        .filter(|family| family.name() == VOICE)
        .collect()
}

fn native_routes() -> BTreeMap<String, RouteBackend> {
    BTreeMap::from([(VOICE.to_owned(), RouteBackend::Native)])
}

struct Loopback {
    address: SocketAddr,
    server: JoinHandle<()>,
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn listen(router: Router) -> Loopback {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fixture bind");
    let address = listener.local_addr().expect("fixture address");
    let server = tokio::spawn(async move {
        axum::serve(listener, router).await.expect("fixture server");
    });
    Loopback { address, server }
}

async fn proxy_response(
    State(seen): State<UnboundedSender<Seen>>,
    request: Request<Body>,
) -> &'static str {
    seen.send((request.method().clone(), request.uri().to_string()))
        .expect("record proxy request");
    PROXY_RESPONSE
}

async fn assert_status_proxies(
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    context: Arc<FamilyContext>,
) {
    let (seen, mut requests) = unbounded_channel();
    let proxy = listen(Router::new().fallback(proxy_response).with_state(seen)).await;
    let auth =
        AuthState::new("fixture-voice".into(), None, Default::default()).expect("fixture auth");
    let mut state = FrontDoorState::new(proxy.address, BackendState::Down, Arc::new(auth));
    state.context = context;
    let table = RouteTable::new(families, &BTreeMap::new(), &state);
    let door = FrontDoor::new(state, table);
    let reply = door
        .handle(
            Request::get(STATUS_PATH)
                .header("host", "127.0.0.1")
                .body(Body::empty())
                .expect("status request"),
            SocketAddr::from(([127, 0, 0, 1], 49152)),
            false,
        )
        .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert!(!reply.headers().contains_key(SERVED_BY_HEADER));
    let body = reply.into_body().collect().await.expect("status body");
    assert_eq!(body.to_bytes().as_ref(), PROXY_RESPONSE.as_bytes());
    assert_eq!(
        requests.try_recv().expect("forwarded request"),
        (Method::GET, STATUS_PATH.to_owned())
    );
    assert_eq!(requests.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn voice_family_registers_dormant() {
    let families = voice_families();
    assert_eq!(families.len(), 1, "exactly one voice family must register");
    let voice = families[0];
    assert_eq!(voice.default_backend(), RouteBackend::Proxy);
    assert_eq!(voice.prefixes(), &["/api/voice"]);
    assert!(voice.route_claims().is_empty());
    let (parts, _) = Request::post("/api/voice/transcribe")
        .body(())
        .expect("voice request")
        .into_parts();
    assert!(
        !voice.claims(&parts),
        "unbound voice must leave Python serving"
    );
    assert_status_proxies(&families, Arc::new(FamilyContext::unconfigured())).await;
}

struct StatusKey(String);

impl KeyResolver for StatusKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok((hash == self.0).then(|| KeyIdentity {
                user_id: "fixture-user".into(),
                machine_id: STATUS_MACHINE.into(),
                key_id: "fixture-key".into(),
            }))
        })
    }
}

struct StatusGrants;

impl GrantService for StatusGrants {
    fn context(&self) -> BoxFut<'_, Result<Option<GrantContext>, LookupError>> {
        Box::pin(async {
            Ok(Some(GrantContext {
                deployment_token: STATUS_DEPLOYMENT.into(),
                fencing_epoch: STATUS_EPOCH,
                signing_secret: STATUS_SIGNING_SECRET.into(),
                local_machine_id: Some(STATUS_MACHINE.into()),
            }))
        })
    }

    fn principal_revoked<'a>(
        &'a self,
        _grant: &'a GrantBundle,
    ) -> BoxFut<'a, Result<bool, LookupError>> {
        Box::pin(async { Ok(false) })
    }
}

fn status_grant(audio_transcribe: AiCapability) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("fixture clock")
        .as_secs() as i64;
    let bundle = GrantBundle {
        version: GRANT_VERSION,
        api_contract: EXPECTED_API_CONTRACT,
        config_revision: 1,
        deployment: GrantDeployment {
            token: STATUS_DEPLOYMENT.into(),
            fencing_epoch: STATUS_EPOCH,
        },
        schema_identity: expected_schema_identity(),
        principal: GrantPrincipal {
            kind: PrincipalKind::Interactive,
            machine_id: STATUS_MACHINE.into(),
            project_id: STATUS_PROJECT.into(),
            execution_id: None,
            session_id: None,
            code_overlay_project_id: None,
        },
        capabilities: GrantCapabilities {
            postgres: PostgresCapability::Unavailable {},
            falkordb: FalkorCapability::Unavailable {},
            qdrant: QdrantCapability::Unavailable {},
            embed: AiCapability::Unavailable {},
            text_generate: AiCapability::Unavailable {},
            tool_chat: AiCapability::Unavailable {},
            audio_transcribe,
            broker_operations: Vec::new(),
        },
        issued_at: now - 10,
        expires_at: now + 300,
        payload_checksum: String::new(),
        signature: String::new(),
    };
    let signed = sign_grant(&bundle, STATUS_SIGNING_SECRET.as_bytes()).expect("sign fixture grant");
    encode_grant_header(&signed).expect("encode fixture grant")
}

struct StatusFixture {
    config_publisher: Arc<ConfigEpochPublisher>,
    door: FrontDoor,
    key: String,
    requests: UnboundedReceiver<Seen>,
    _proxy: Loopback,
    _home: tempfile::TempDir,
}

impl StatusFixture {
    async fn get(&self, key: Option<&str>, grant: Option<&str>) -> Response<Body> {
        self.send(Request::get(STATUS_PATH), Body::empty(), key, grant)
            .await
    }

    async fn send(
        &self,
        request: Builder,
        body: Body,
        key: Option<&str>,
        grant: Option<&str>,
    ) -> Response<Body> {
        let mut request = request.header("host", "127.0.0.1");
        if let Some(key) = key {
            request = request.header("authorization", format!("Bearer {key}"));
        }
        if let Some(grant) = grant {
            request = request.header("x-gobby-runtime-grant", grant);
        }
        self.door
            .handle(
                request.body(body).expect("Voice request"),
                SocketAddr::from(([127, 0, 0, 1], 49152)),
                false,
            )
            .await
    }
}

async fn status_fixture(snapshot: Option<VoiceStatusSnapshot>) -> StatusFixture {
    voice_http_fixture(snapshot, ConfigEpoch::unpublished(), |state| state).await
}

async fn voice_http_fixture(
    snapshot: Option<VoiceStatusSnapshot>,
    epoch: ConfigEpoch,
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> StatusFixture {
    voice_http_fixture_with_services(snapshot, epoch, Extensions::new(), configure).await
}

async fn voice_http_fixture_with_services(
    snapshot: Option<VoiceStatusSnapshot>,
    epoch: ConfigEpoch,
    extensions: Extensions,
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> StatusFixture {
    let home = tempfile::tempdir().expect("voice fixture home");
    voice_http_fixture_in(home, None, snapshot, epoch, extensions, configure).await
}

async fn voice_http_fixture_in(
    home: tempfile::TempDir,
    pool: Option<Arc<Pool>>,
    snapshot: Option<VoiceStatusSnapshot>,
    epoch: ConfigEpoch,
    mut extensions: Extensions,
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> StatusFixture {
    let families = voice_families();
    let routes = native_routes();
    extensions.insert(GrantTable::build(&families, &[]).expect("fixture grant table"));
    let grants: Arc<dyn GrantService> = Arc::new(StatusGrants);
    extensions.insert(grants);
    if let Some(snapshot) = snapshot {
        extensions.insert(snapshot);
    }
    let (config_publisher, config) = config_channel(epoch);
    let context = Arc::new(FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: pool,
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher: Arc::clone(&config_publisher),
        startup: None,
        extensions,
    }));
    start_families(
        &activation_plan(&families, &routes),
        &context,
        Duration::from_secs(1),
    )
    .await
    .expect("fixture family startup");

    let (seen, requests) = unbounded_channel();
    let proxy = listen(Router::new().fallback(proxy_response).with_state(seen)).await;
    let key = api_key_format::encode(&[0x47; 32]);
    let auth = AuthState::new(
        "fixture-voice".into(),
        Some(Arc::new(StatusKey(api_key_format::hash(&key)))),
        Default::default(),
    )
    .expect("fixture auth");
    let mut state = configure(FrontDoorState::new(
        proxy.address,
        BackendState::Down,
        Arc::new(auth),
    ));
    state.context = context;
    let table = RouteTable::new(&families, &routes, &state);
    StatusFixture {
        config_publisher,
        door: FrontDoor::new(state, table),
        key,
        requests,
        _proxy: proxy,
        _home: home,
    }
}

fn bound_status() -> VoiceStatusSnapshot {
    VoiceStatusSnapshot {
        enabled: true,
        stt_enabled: false,
        tts_enabled: false,
    }
}

async fn status_json(reply: Response<Body>) -> Value {
    let body = reply.into_body().collect().await.expect("status body");
    serde_json::from_slice(&body.to_bytes()).expect("JSON voice status")
}

#[tokio::test]
async fn configured_native_voice_serves_status_without_proxying() {
    let mut fixture = status_fixture(Some(bound_status())).await;
    let grant = status_grant(AiCapability::Daemon {});
    let reply = fixture.get(Some(&fixture.key), Some(&grant)).await;

    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        reply
            .headers()
            .get(SERVED_BY_HEADER)
            .and_then(|value| value.to_str().ok()),
        Some("gdaemon"),
        "configured native Voice must serve status"
    );
    let status = status_json(reply).await;
    assert_eq!(status["enabled"], json!(true));
    assert_eq!(status["stt_enabled"], json!(false));
    assert_eq!(status["tts_enabled"], json!(false));
    assert_eq!(fixture.requests.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn native_voice_status_refuses_missing_and_wrong_grants() {
    let mut fixture = status_fixture(Some(bound_status())).await;
    let wrong_grant = status_grant(AiCapability::Unavailable {});
    let rejected = [
        ("missing_grant", fixture.get(Some(&fixture.key), None).await),
        (
            "wrong_capability",
            fixture.get(Some(&fixture.key), Some(&wrong_grant)).await,
        ),
        ("missing_auth", fixture.get(None, None).await),
    ];
    assert_eq!(
        rejected.each_ref().map(|(_, reply)| reply.status()),
        [StatusCode::UNAUTHORIZED; 3],
        "key without a grant, wrong capability, and anonymous"
    );
    for (code, reply) in rejected {
        assert_eq!(status_json(reply).await["code"], json!(code));
    }
    assert_eq!(fixture.requests.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn admitted_native_voice_status_without_snapshot_is_unavailable() {
    let mut fixture = status_fixture(None).await;
    let grant = status_grant(AiCapability::Daemon {});
    let reply = fixture.get(Some(&fixture.key), Some(&grant)).await;
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        status_json(reply).await["code"],
        json!("voice_status_unavailable")
    );
    assert_eq!(fixture.requests.try_recv(), Err(TryRecvError::Empty));
}

// A complete, nonempty mono PCM16 WAV at 24 kHz, from three synthetic samples.
const REFERENCE_WAV: &[u8] = b"RIFF\x2a\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\xc0\x5d\x00\x00\x80\xbb\x00\x00\x02\x00\x10\x00data\x06\x00\x00\x00\x01\x00\x02\x00\x03\x00";
const REFERENCE_TEXT: &str = "Reference transcript.";

#[derive(Clone)]
struct CraneFixture {
    seen: UnboundedSender<Seen>,
    expected: Value,
}

async fn crane_response(
    State(fixture): State<CraneFixture>,
    request: Request<Body>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    fixture
        .seen
        .send((parts.method.clone(), parts.uri.to_string()))
        .expect("record Crane request");
    let response = Response::builder();
    match (parts.method, parts.uri.path()) {
        (Method::GET, "/ready") => response
            .header("content-type", "application/json")
            .body(Body::from(r#"{"ready":true}"#)),
        (Method::POST, "/v1/audio/speech") => {
            let bytes = body
                .collect()
                .await
                .expect("speech request body")
                .to_bytes();
            if serde_json::from_slice::<Value>(&bytes).ok().as_ref() != Some(&fixture.expected) {
                response
                    .status(StatusCode::BAD_REQUEST)
                    .body(Body::from("unexpected speech request"))
            } else {
                let chunks = [b"\x01".as_slice(), b"\x00\x02", b"\x00", b"\x03\x00"];
                response
                    .header("content-type", "audio/pcm")
                    .header("x-audio-channels", "1")
                    .header("x-audio-format", "s16le")
                    .header("x-sample-rate", "24000")
                    .body(Body::from_stream(stream::iter(
                        chunks.map(|chunk| Ok::<_, Infallible>(Bytes::from_static(chunk))),
                    )))
            }
        }
        _ => response.status(StatusCode::NOT_FOUND).body(Body::empty()),
    }
    .expect("fixture response")
}

async fn fake_crane() -> (Loopback, UnboundedReceiver<Seen>) {
    let (seen, requests) = unbounded_channel();
    let expected = json!({
        "model": "Qwen3-TTS-12Hz-0.6B-Base",
        "input": "Hello.",
        "reference_audio": format!(
            "data:audio/wav;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(REFERENCE_WAV)
        ),
        "reference_text": REFERENCE_TEXT,
        "stream": true,
        "response_format": "pcm",
    });
    let router = Router::new()
        .fallback(crane_response)
        .with_state(CraneFixture { seen, expected });
    (listen(router).await, requests)
}

#[tokio::test]
async fn crane_contract_runs_from_native_family() {
    let (crane, mut requests) = fake_crane().await;
    let home = tempfile::tempdir().expect("voice fixture home");
    let reference = home.path().join("reference.wav");
    std::fs::write(&reference, REFERENCE_WAV).expect("fixture reference WAV");
    let values = json!({
        "voice.enabled": true,
        "voice.tts_provider": "crane",
        "voice.tts_crane_url": format!("http://{}", crane.address),
        "voice.tts_reference_audio": reference.to_str().expect("fixture path"),
        "voice.tts_reference_text": REFERENCE_TEXT,
    });
    let (config_publisher, config) = config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(serde_json::from_value(values).expect("fixture config")),
    });
    let context = Arc::new(FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    }));
    let families = voice_families();
    let entries = activation_plan(&families, &native_routes());
    let report = start_families(&entries, &context, Duration::from_secs(1))
        .await
        .expect("fixture family startup");
    let started: Vec<_> = entries
        .iter()
        .filter(|entry| entry.backend == RouteBackend::Native)
        .map(|entry| entry.family.name())
        .filter(|name| {
            !report
                .ordinary
                .iter()
                .any(|failure| failure.family == *name)
        })
        .collect();
    assert!(
        started.contains(&VOICE),
        "voice family must start when selected"
    );

    // The engine is intentionally unbound at this checkpoint. The typed Crane
    // adapter tests later exercise the fixture's request and PCM contract.
    assert_status_proxies(&families, context).await;
    assert_eq!(
        requests.try_recv(),
        Err(TryRecvError::Empty),
        "dormant family must not contact the configured Crane endpoint"
    );
}
