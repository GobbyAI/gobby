//! Real-network admission and frame parity for the worker-independent mode.

use std::net::SocketAddr;
use std::time::Duration;
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::FutureExt;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::cookie::SessionCookieVerifier;
use gobby_daemon::websocket::transport::{NativeWs, Settings};
#[cfg(unix)]
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

use crate::admission_cookie::{USER as COOKIE_USER, insert_session, run_database};
#[cfg(unix)]
use crate::admission_local::{BREAK_GLASS, CredentialHome};
use crate::http_replay::corpus::parse_case;
use crate::native_ws_transport::{
    body_after, handshake, serve_front_door_on, status, upgrade_request,
};

use super::*;

const TRANSPORT: &str = include_str!("../../../../tests/fixtures/seam_ws/transport.json");
const LIVE_COOKIE: &str = "fixture-live-session";
const EXPIRED_COOKIE: &str = "fixture-expired-session";
const SESSION: &str = "40000000-0000-4000-8000-000000000001";
const PROJECT: &str = "40000000-0000-4000-8000-000000000002";
const MACHINE: &str = "40000000-0000-4000-8000-000000000003";
#[cfg(unix)]
const SIGNING_KEY: [u8; 32] = [41; 32];

fn machine_key() -> String {
    api_key_format::encode(&[42; 32])
}

fn failing_key() -> String {
    api_key_format::encode(&[43; 32])
}

struct PublicKeys {
    ordinary: String,
    machine: String,
    failure: String,
}

impl KeyResolver for PublicKeys {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            if hash == self.failure {
                anyhow::bail!("injected WS verifier failure");
            }
            Ok(
                (hash == self.ordinary || hash == self.machine).then(|| KeyIdentity {
                    user_id: FIXTURE_USER.into(),
                    machine_id: FIXTURE_MACHINE.into(),
                    key_id: FIXTURE_KEY.into(),
                }),
            )
        })
    }
}

struct EntryAuthority;

impl CapabilityLiveness for EntryAuthority {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(claims.session_id == SESSION && claims.project_id == PROJECT) })
    }
}

impl AgentAuthority for EntryAuthority {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(CapabilityLiveness::is_live(self, claims).await) })
    }

    fn resolve_session<'a>(
        &'a self,
        reference: &'a str,
        project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            Ok((reference == SESSION && project_id == PROJECT).then(|| SESSION.to_owned()))
        })
    }
}

fn settings() -> Settings {
    serde_json::from_value(json!({
        "max_message_size": 5 * 1024 * 1024,
        "ping_interval": 30,
        "ping_timeout": 10,
    }))
    .expect("valid native WebSocket settings")
}

struct EntryFixture {
    native: NativeWs,
    backend: TcpListener,
    browser_testing: Arc<BrowserTestingRegistry>,
    cookies: Option<Arc<SessionCookieVerifier>>,
    events: mpsc::UnboundedReceiver<BridgeEvent>,
    sender: mpsc::UnboundedSender<BridgeEvent>,
    testing_cookie: String,
    #[cfg(unix)]
    home: CredentialHome,
    #[cfg(not(unix))]
    home: tempfile::TempDir,
}

impl EntryFixture {
    async fn new(settings: Option<Settings>, cookies: Option<Arc<SessionCookieVerifier>>) -> Self {
        let backend = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("fixture worker socket");
        let address = backend.local_addr().expect("fixture worker address");
        let native = NativeWs::new(
            BroadcastBroker::default(),
            "seam-entry-secret".into(),
            None,
            address,
        )
        .with_leg_free(settings);
        #[cfg(unix)]
        let home = CredentialHome::new(BREAK_GLASS);
        #[cfg(not(unix))]
        let home = tempfile::tempdir().expect("a temporary fixture home");
        std::fs::write(
            home.path().join("bootstrap.yaml"),
            format!("api_key: {}\n", machine_key()),
        )
        .expect("write the fixture bootstrap");
        #[cfg(unix)]
        write_capability_signing_key(home.path(), &SIGNING_KEY).expect("write fixture signing key");
        let browser_testing = Arc::new(BrowserTestingRegistry::new());
        let token = browser_testing.mint(
            FIXTURE_USER,
            &AgentClaims {
                kind: "session".into(),
                session_id: SESSION.into(),
                project_id: PROJECT.into(),
                machine_id: MACHINE.into(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 0,
                exp: 0,
            },
        );
        let (sender, events) = mpsc::unbounded_channel();
        Self {
            native,
            backend,
            browser_testing,
            cookies,
            events,
            sender,
            testing_cookie: format!("gobby_session={token}"),
            home,
        }
    }

    async fn listen(&self, entry: &str, bind: SocketAddr) -> SocketAddr {
        let (_, gate) = oneshot::channel();
        let family: &'static BridgeFamily = Box::leak(Box::new(BridgeFamily(Mutex::new(Some(
            Arc::new(BridgeProbe {
                events: self.sender.clone(),
                gate: tokio::sync::Mutex::new(Some(gate)),
                announce_lifecycle: true,
            }),
        )))));
        let resolver = PublicKeys {
            ordinary: api_key_format::hash(&fixture_key()),
            machine: api_key_format::hash(&machine_key()),
            failure: api_key_format::hash(&failing_key()),
        };
        let auth = Arc::new(
            AuthState::new(
                "seam-entry-secret".into(),
                Some(Arc::new(resolver)),
                self.home.path().join("bootstrap.yaml"),
            )
            .expect("fixture authentication state"),
        );
        let mut state = FrontDoorState::new(
            self.backend.local_addr().expect("backend address"),
            BackendState::Down,
            auth,
        )
        .with_browser_testing(
            BrowserTestingOwner::Native,
            Arc::clone(&self.browser_testing),
            Arc::new(EntryAuthority),
        );
        state.ws_listener = entry == "direct";
        state.native_ws = self.native.clone();
        state.credential_home = Some(Arc::from(self.home.path()));
        state.session_cookies = self.cookies.clone();
        state.agent_authority = Some(Arc::new(EntryAuthority));
        let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [family];
        let routes = BTreeMap::from([(family.name().to_owned(), RouteBackend::Native)]);
        let table = RouteTable::new(&families, &routes, &state);
        serve_front_door_on(FrontDoor::new(state, table), bind).await
    }

    fn headers(&self, credential: &str) -> Vec<(&'static str, String)> {
        let bearer = |key| ("authorization", format!("Bearer {key}"));
        match credential {
            "none" => vec![],
            "wrong_scheme" => vec![("authorization", "Basic fixture".into())],
            "invalid_bearer" => vec![bearer("invalid-fixture-key".to_owned())],
            "api_key" => vec![bearer(fixture_key())],
            "machine_key" => vec![bearer(machine_key())],
            "machine_key_selector" => vec![
                bearer(machine_key()),
                ("x-gobby-session-id", SESSION.into()),
            ],
            "cookie" => vec![("cookie", format!("gobby_session={LIVE_COOKIE}"))],
            "expired_cookie" => vec![("cookie", format!("gobby_session={EXPIRED_COOKIE}"))],
            "testing_cookie" => vec![("cookie", self.testing_cookie.clone())],
            #[cfg(unix)]
            "break_glass" => vec![("x-gobby-break-glass", BREAK_GLASS.into())],
            #[cfg(unix)]
            "agent_token" => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .expect("system clock")
                    .as_secs() as i64;
                vec![bearer(mint_agent_token(
                    &SIGNING_KEY,
                    &AgentTokenClaims {
                        session_id: SESSION,
                        project_id: PROJECT,
                        machine_id: MACHINE,
                        iat: now - 60,
                        exp: now + 600,
                        agent_run_id: None,
                        managed_execution_id: None,
                        kind: Some("session"),
                    },
                ))]
            }
            "failing_key" => vec![bearer(failing_key())],
            _ => panic!("unexpected credential in the WebSocket recording: {credential}"),
        }
    }

    fn assert_no_leg(&self) {
        assert!(
            self.backend.accept().now_or_never().is_none(),
            "public upgrade dialed the worker"
        );
    }

    async fn connected(&mut self, public: &mut Public, context: &str) -> Caller {
        assert_eq!(public.text(context).await, CONNECTED_REPLY);
        let Some(BridgeEvent::Connected(caller)) = within(context, self.events.recv()).await else {
            panic!("{context}: connect callback missing");
        };
        caller
    }

    async fn disconnect(&mut self, public: Public, context: &str) {
        drop(public);
        assert_eq!(
            within(context, self.events.recv()).await,
            Some(BridgeEvent::Disconnected(WsDisconnectReason::SocketClose)),
            "{context}"
        );
    }
}

async fn peer_address() -> SocketAddr {
    let route = tokio::net::UdpSocket::bind("0.0.0.0:0")
        .await
        .expect("local route socket");
    route
        .connect("192.0.2.1:9")
        .await
        .expect("local non-loopback route");
    let mut address = route.local_addr().expect("local non-loopback address");
    assert!(
        !address.ip().is_loopback(),
        "peer-address test needs non-loopback input"
    );
    address.set_port(0);
    address
}

async fn connect(
    address: SocketAddr,
    path: &str,
    host: &str,
    headers: &[(&str, String)],
) -> (tokio::net::TcpStream, String, Vec<u8>) {
    let headers: Vec<_> = headers
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    let request = upgrade_request(path, &headers)
        .replace("host: gobby.test\r\n", &format!("host: {host}\r\n"));
    within(path, handshake(address, request)).await
}

#[derive(Deserialize)]
struct RecordedEntry {
    entry: String,
    path: String,
    credential: String,
    status: u16,
    body: Option<String>,
    close: Option<RecordedClose>,
    welcome: Option<String>,
}

#[derive(Deserialize)]
struct RecordedClose {
    code: u16,
    reason: String,
}

fn expected_close(code: u16, reason: &str) -> Message {
    Message::Close(Some(CloseFrame {
        code: CloseCode::from(code),
        reason: reason.to_owned().into(),
    }))
}

fn assert_welcome(actual: &str, recorded: &str, context: &str) {
    let value: Value = serde_json::from_str(actual).expect("welcome must be a JSON object");
    let client_id = value["client_id"]
        .as_str()
        .expect("welcome has a client ID");
    assert_eq!(
        uuid::Uuid::parse_str(client_id)
            .expect("client ID is a UUID")
            .get_version_num(),
        4,
        "{context}"
    );
    let user_id = value["user_id"].as_str().expect("welcome has a user ID");
    let expected = recorded
        .replace("@client_id@", client_id)
        .replace("@api_key_user@", FIXTURE_USER);
    if expected.contains("@local_web_id@") {
        let suffix = user_id
            .strip_prefix("local-web-")
            .expect("browser welcome has a local web ID");
        assert!(
            suffix.len() == 8 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "{context}: browser welcome ID"
        );
    }
    assert_eq!(
        actual,
        expected.replace("@local_web_id@", user_id),
        "{context}"
    );
}

fn assert_admitted(caller: Caller, credential: &str, context: &str) {
    match credential {
        "api_key" | "machine_key_selector" => assert_eq!(caller, fixture_caller(), "{context}"),
        "cookie" => assert_eq!(
            caller,
            Caller::Browser {
                user_id: COOKIE_USER.into()
            },
            "{context}"
        ),
        "testing_cookie" => {
            let Caller::BrowserConfined(scope) = caller else {
                panic!("{context}: expected a confined browser, got {caller:?}")
            };
            assert_eq!(scope.project_id, PROJECT, "{context}");
            assert_eq!(scope.session_id.as_deref(), Some(SESSION), "{context}");
        }
        _ => panic!("{context}: unexpected admitted credential {credential}"),
    }
}

#[tokio::test]
async fn native_admission_matches_python_transport_matrix() {
    let Some(run) = tokio::task::spawn_blocking(|| {
        let (run, mut client) = run_database()?;
        insert_session(&mut client, LIVE_COOKIE, "1 hour");
        insert_session(&mut client, EXPIRED_COOKIE, "-1 hour");
        Some(run)
    })
    .await
    .expect("initialize isolated cookie rows") else {
        return;
    };
    let pool = Arc::new(
        Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-admission-cookie-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("isolated cookie pool"),
    );
    let mut fixture = EntryFixture::new(
        Some(settings()),
        Some(Arc::new(SessionCookieVerifier::new(pool))),
    )
    .await;
    let browser = fixture.listen("browser", ([127, 0, 0, 1], 0).into()).await;
    let direct = fixture.listen("direct", ([127, 0, 0, 1], 0).into()).await;
    let remote = fixture.listen("browser", peer_address().await).await;
    let rows: BTreeMap<String, RecordedEntry> =
        serde_json::from_str(TRANSPORT).expect("recorded entry matrix");
    for (case, row) in rows {
        #[cfg(not(unix))]
        if matches!(row.credential.as_str(), "break_glass" | "agent_token") {
            continue;
        }
        let address = match (row.entry.as_str(), case.as_str()) {
            ("direct", _) => direct,
            ("browser", "testing_cookie_non_loopback_peer") => remote,
            ("browser", _) => browser,
            (entry, _) => panic!("{case}: unexpected entry {entry}"),
        };
        let host = if case == "testing_cookie_non_loopback_host" {
            "other.invalid"
        } else {
            "127.0.0.1"
        };
        let (mut stream, head, rest) =
            connect(address, &row.path, host, &fixture.headers(&row.credential)).await;
        let (expected_status, expected_body) = if case == "direct_testing_cookie" {
            // The Python recording reached the HTTP fallback. The leg-free direct
            // entry applies the Python WebSocket owner's missing-bearer refusal.
            assert_eq!(row.status, 403, "{case}: recorded fallback status");
            assert_eq!(
                row.body.as_deref(),
                Some(""),
                "{case}: recorded fallback body"
            );
            (401, Some("Unauthorized: Missing Authorization header\n"))
        } else {
            (row.status, row.body.as_deref())
        };
        assert_eq!(status(&head), expected_status, "{case}: {head}");
        if let Some(body) = expected_body {
            assert_eq!(
                body_after(&mut stream, &head, rest).await,
                body.as_bytes(),
                "{case}: raw HTTP response"
            );
            assert!(
                fixture.events.try_recv().is_err(),
                "{case}: refused HTTP request ran hooks"
            );
            continue;
        }
        let mut public = Public::upgraded(stream, head, rest).await;
        if let Some(close) = row.close {
            assert_eq!(
                public.next(&case).await,
                expected_close(close.code, &close.reason),
                "{case}"
            );
            assert!(
                fixture.events.try_recv().is_err(),
                "{case}: refused socket ran hooks"
            );
        } else {
            let recorded = row.welcome.expect("admitted case records a welcome");
            assert_welcome(&public.text(&case).await, &recorded, &case);
            assert_admitted(
                fixture.connected(&mut public, &case).await,
                &row.credential,
                &case,
            );
            fixture.disconnect(public, &case).await;
        }
    }
    fixture.assert_no_leg();
    tokio::task::spawn_blocking(move || drop(run))
        .await
        .expect("remove isolated run database");
}

#[cfg(unix)]
#[tokio::test]
async fn tool_call_socket_refuses_a_signed_agent_before_admission() {
    let fixture = EntryFixture::new(Some(settings()), None).await;
    let address = fixture.listen("browser", ([127, 0, 0, 1], 0).into()).await;
    let (stream, head, rest) =
        connect(address, "/ws", "127.0.0.1", &fixture.headers("agent_token")).await;
    let mut public = Public::upgraded(stream, head, rest).await;
    assert_eq!(
        public.next("agent tool call socket").await,
        expected_close(4401, "Authentication required")
    );
    assert!(fixture.events.is_empty());
    fixture.assert_no_leg();
}

#[tokio::test]
async fn tool_call_socket_refuses_a_confined_browser_after_admission() {
    let context = "confined browser tool call socket";
    let mut fixture = EntryFixture::new(Some(settings()), None).await;
    let address = fixture.listen("browser", ([127, 0, 0, 1], 0).into()).await;
    let (stream, head, rest) = connect(
        address,
        "/ws",
        "127.0.0.1",
        &fixture.headers("testing_cookie"),
    )
    .await;
    let mut public = Public::upgraded(stream, head, rest).await;
    let welcome: Value = serde_json::from_str(&public.text(context).await).expect("socket welcome");
    assert_eq!(welcome["type"], "connection_established");
    assert_admitted(
        fixture.connected(&mut public, context).await,
        "testing_cookie",
        context,
    );
    public
        .send(Message::text(
            json!({
                "type": "tool_call",
                "request_id": "mux-confined",
                "mcp": "mux-unknown",
                "tool": "echo",
                "args": {"text": "hello"}
            })
            .to_string(),
        ))
        .await;
    let refusal: Value = serde_json::from_str(&public.text(context).await).expect("socket refusal");
    assert_eq!(
        refusal,
        json!({
            "type": "error",
            "code": "ERROR",
            "message": "Browser message refused"
        })
    );
    assert!(fixture.events.is_empty());
    fixture.disconnect(public, context).await;
    fixture.assert_no_leg();
}

#[tokio::test]
async fn direct_entry_preserves_outer_resolver_unavailable() {
    let fixture = EntryFixture::new(Some(settings()), None).await;
    let direct = fixture.listen("direct", ([127, 0, 0, 1], 0).into()).await;
    let (mut stream, head, rest) = connect(
        direct,
        "/seam-oracle",
        "127.0.0.1",
        &fixture.headers("failing_key"),
    )
    .await;
    assert_eq!(status(&head), 503, "direct verifier failure: {head}");
    let body = body_after(&mut stream, &head, rest).await;
    let refusal: Value = serde_json::from_slice(&body).expect("front-door refusal JSON");
    assert_eq!(refusal["code"], "key_resolver_unavailable");
    assert!(fixture.events.is_empty(), "refused HTTP request ran hooks");
    fixture.assert_no_leg();
}

async fn replay(
    fixture: &mut EntryFixture,
    address: SocketAddr,
    credential: &str,
    recorded: &str,
) -> (Caller, Vec<String>) {
    let value = serde_json::from_str(recorded).expect("Python frame recording");
    let case = parse_case(&value).expect("valid v3 WebSocket case");
    let mut headers = fixture.headers(credential);
    if credential == "api_key" {
        for key in [
            "x-gobby-user-id",
            "x-gobby-machine-id",
            "x-gobby-key-id",
            "x-gobby-front-door",
        ] {
            headers.push((key, "forged".into()));
        }
    }
    let (stream, head, rest) = connect(address, "/ws", "127.0.0.1", &headers).await;
    let mut public = Public::upgraded(stream, head, rest).await;
    let welcome: Value = serde_json::from_str(&public.text(&case.name).await)
        .expect("native socket sends welcome before replay");
    assert_eq!(welcome["type"], "connection_established", "{}", case.name);
    let identity = fixture.connected(&mut public, &case.name).await;
    let invocation = case.invocation.expect("v3 WebSocket invocation");
    let frames = invocation["frames"].as_array().expect("recorded requests");
    let response = case.response.expect("v3 WebSocket response");
    let expected = response.as_array().expect("recorded responses");
    assert_eq!(
        frames.len(),
        expected.len(),
        "{} uses one response per frame",
        case.name
    );
    let mut replies = Vec::new();
    for (frame, expected) in frames.iter().zip(expected) {
        public
            .send(Message::text(
                frame.as_str().expect("recorded request text"),
            ))
            .await;
        let reply = public.text(&case.name).await;
        assert_eq!(
            reply,
            expected.as_str().expect("recorded response text"),
            "{}",
            case.name
        );
        replies.push(reply);
    }
    fixture.disconnect(public, &case.name).await;
    (identity, replies)
}

macro_rules! frame_recording {
    ($name:literal) => {
        include_str!(concat!(
            "../../../../tests/fixtures/seam_ws/frame_",
            $name,
            ".json"
        ))
    };
}

#[tokio::test]
async fn leg_free_replays_python_messages_without_bound_worker() {
    let mut fixture = EntryFixture::new(Some(settings()), None).await;
    let browser = fixture.listen("browser", ([127, 0, 0, 1], 0).into()).await;
    for recording in [frame_recording!("ping"), frame_recording!("unknown")] {
        let (caller, _) = replay(&mut fixture, browser, "api_key", recording).await;
        assert_eq!(caller, fixture_caller());
    }
    for recording in [
        frame_recording!("confined_type"),
        frame_recording!("confined_selector"),
    ] {
        let (caller, _) = replay(&mut fixture, browser, "testing_cookie", recording).await;
        assert_admitted(caller, "testing_cookie", "confined frame replay");
    }
    let recorded = frame_recording!("machine_key_selector");
    let selected = replay(&mut fixture, browser, "machine_key_selector", recorded).await;
    let unselected = replay(&mut fixture, browser, "machine_key", recorded).await;
    assert_eq!(
        selected, unselected,
        "header grants neither scope nor a different reply"
    );
    assert_eq!(selected.0, fixture_caller());
    fixture.assert_no_leg();
}

/// Ruling 48ef863c: a binary frame that does not decode meets the broker's invalid-JSON
/// answer and leaves the socket as any other invalid input does.
#[tokio::test]
async fn leg_free_undecodable_binary_is_invalid_json() {
    const INVALID_JSON: &str =
        r#"{"type": "error", "code": "ERROR", "message": "Invalid JSON format"}"#;
    let mut fixture = EntryFixture::new(Some(settings()), None).await;
    let browser = fixture.listen("browser", ([127, 0, 0, 1], 0).into()).await;
    let (stream, head, rest) =
        connect(browser, "/ws", "127.0.0.1", &fixture.headers("api_key")).await;
    let mut public = Public::upgraded(stream, head, rest).await;
    public.text("welcome").await;
    fixture.connected(&mut public, "undecodable binary").await;
    let frames: [&[u8]; 4] = [
        b"\x80{}",
        // A lone UTF-16 surrogate after a little-endian byte order mark.
        b"\xFF\xFE\x00\xD8",
        // A UTF-32 code point beyond Unicode after a big-endian byte order mark.
        b"\x00\x00\xFE\xFF\x00\x11\x00\x00",
        // An odd UTF-16 length.
        b"{\x00}",
    ];
    for frame in frames {
        public.send(Message::binary(frame.to_vec())).await;
        assert_eq!(
            public.text("undecodable binary").await,
            INVALID_JSON,
            "{frame:?}"
        );
    }
    public.send(Message::text(r#"{"type":"ping"}"#)).await;
    assert_eq!(
        public.text("ping after undecodable binary").await,
        r#"{"type": "pong", "latency": 0.0}"#
    );
    fixture.disconnect(public, "undecodable binary").await;
    fixture.assert_no_leg();
}

#[tokio::test]
async fn disabled_native_ws_uses_legacy_unavailable_outcomes() {
    let fixture = EntryFixture::new(None, None).await;
    let browser = fixture.listen("browser", ([127, 0, 0, 1], 0).into()).await;
    let direct = fixture.listen("direct", ([127, 0, 0, 1], 0).into()).await;
    let headers = fixture.headers("api_key");
    let (_, head, _) = connect(direct, "/seam-oracle", "127.0.0.1", &headers).await;
    assert_eq!(status(&head), 503, "disabled direct entry: {head}");
    let (stream, head, rest) = connect(browser, "/ws", "127.0.0.1", &headers).await;
    let mut public = Public::upgraded(stream, head, rest).await;
    assert_eq!(
        public.next("disabled browser entry").await,
        expected_close(1013, "WebSocket server unavailable")
    );
    let malformed = upgrade_request("/seam-oracle", &[("authorization", &headers[0].1)])
        .replace("sec-websocket-version: 13", "sec-websocket-version: 8");
    let (_, head, _) = within("outer handshake refusal", handshake(direct, malformed)).await;
    assert_eq!(
        status(&head),
        426,
        "version refused before disabled admission: {head}"
    );
    fixture.assert_no_leg();
}

#[tokio::test]
async fn daemon_defaults_keep_old_bridge_corpora() {
    let (terminal_frames, envelope_cases) =
        crate::native_ws_transport::replay_default_bridge_corpora().await;
    assert!(terminal_frames > 0, "terminal manifest lists no fixtures");
    assert!(envelope_cases > 0, "envelope corpus lists no cases");
}
