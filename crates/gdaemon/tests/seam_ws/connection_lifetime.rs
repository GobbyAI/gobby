//! How long an admitted public socket lives, in both transport modes.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Method, Request, Response};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::cookie::SessionCookieVerifier;
use gobby_daemon::front_door::auth::PostgresKeyResolver;
use gobby_daemon::nodes::channel::ChannelTiming;
use gobby_daemon::websocket::transport::Settings;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};

use crate::admission_cookie::{USER, insert_session, run_database};
use crate::common::channel::channel_timing;
use crate::native_ws_transport::{Leg, Public, SeamBridge, handshake, status, upgrade_request};

use super::*;

const MACHINE: &str = "42000000-0000-4000-8000-000000000001";
const OWNER: &str = "42000000-0000-4000-8000-000000000002";
const KEY_ID: &str = "42000000-0000-4000-8000-000000000003";
const PROJECT: &str = "42000000-0000-4000-8000-000000000004";
const SESSION: &str = "42000000-0000-4000-8000-000000000005";
const OTHER_SESSION: &str = "42000000-0000-4000-8000-000000000006";

const LOGOUT: (&str, &str) = ("POST", "/api/auth/logout");
const REVOKE: (&str, &str) = ("DELETE", "/api/auth/keys/fixture");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Bridged,
    LegFree,
}

const MODES: [Mode; 2] = [Mode::Bridged, Mode::LegFree];

/// No periodic check falls into a test that runs under this timing. A loaded host may not cut
/// a check short either, so each one gets the time it has in production.
fn no_period() -> ChannelTiming {
    ChannelTiming {
        key_recheck: Duration::from_secs(3600),
        idle_timeout: Duration::from_secs(3600),
        recheck_deadline: ChannelTiming::default().recheck_deadline,
        ..channel_timing()
    }
}

/// [`no_period`] for a test in which a check may get no answer at all.
fn no_period_silent() -> ChannelTiming {
    ChannelTiming {
        recheck_deadline: channel_timing().recheck_deadline,
        ..no_period()
    }
}

/// The limit lies well past a short outage of two periods, also on a loaded host.
fn outage_timing() -> ChannelTiming {
    ChannelTiming {
        idle_timeout: Duration::from_secs(3),
        ..channel_timing()
    }
}

#[derive(Clone, Copy)]
enum Answer {
    Known,
    Failing,
    Silent,
}

struct Keys {
    known: Mutex<HashMap<String, KeyIdentity>>,
    answer: Mutex<Answer>,
    asked: AtomicUsize,
    /// The next answer is the last one that knows its key.
    last: AtomicBool,
}

impl Keys {
    fn new() -> Self {
        let known = [1, 2].map(|seed| {
            let identity = KeyIdentity {
                user_id: FIXTURE_USER.into(),
                machine_id: FIXTURE_MACHINE.into(),
                key_id: format!("fixture-key-{seed}"),
            };
            (api_key_format::hash(&key(seed)), identity)
        });
        Self {
            known: Mutex::new(known.into()),
            answer: Mutex::new(Answer::Known),
            asked: AtomicUsize::new(0),
            last: AtomicBool::new(false),
        }
    }

    fn forget(&self, seed: u8) {
        let hash = api_key_format::hash(&key(seed));
        self.known.lock().unwrap().remove(&hash);
    }

    fn change(&self, seed: u8, change: impl FnOnce(&mut KeyIdentity)) {
        let hash = api_key_format::hash(&key(seed));
        change(self.known.lock().unwrap().get_mut(&hash).unwrap());
    }

    fn answer(&self, answer: Answer) {
        *self.answer.lock().unwrap() = answer;
    }

    fn asked(&self) -> usize {
        self.asked.load(Ordering::SeqCst)
    }
}

impl KeyResolver for Keys {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let answer = *self.answer.lock().unwrap();
            match answer {
                Answer::Known => {}
                Answer::Failing => anyhow::bail!("fixture outage"),
                Answer::Silent => std::future::pending::<()>().await,
            }
            let mut known = self.known.lock().unwrap();
            Ok(if self.last.swap(false, Ordering::SeqCst) {
                known.remove(hash)
            } else {
                known.get(hash).cloned()
            })
        })
    }
}

/// Every session is live until a test ends it.
#[derive(Default)]
struct Runs {
    ended: Mutex<HashSet<String>>,
    unreadable: AtomicBool,
    /// The next check is the last one that gets an answer.
    last: AtomicBool,
}

impl Runs {
    fn end(&self, session: &str) {
        self.ended.lock().unwrap().insert(session.into());
    }

    fn outage(&self, on: bool) {
        self.unreadable.store(on, Ordering::SeqCst);
    }

    fn live(&self, claims: &AgentClaims) -> bool {
        !self.ended.lock().unwrap().contains(&claims.session_id)
    }
}

/// As the hub's own check: a failed read is `false` for a request, and an error here.
impl CapabilityLiveness for Runs {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            if self.unreadable.load(Ordering::SeqCst) {
                return Err(AuthorityUnavailable);
            }
            if self.last.swap(false, Ordering::SeqCst) {
                self.outage(true);
            }
            Ok(self.live(claims))
        })
    }
}

impl AgentAuthority for Runs {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(self.live(claims)) })
    }

    fn resolve_session<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

/// Answers the two credential routes in this process.
struct NativeRoutes;

static NATIVE_ROUTES: NativeRoutes = NativeRoutes;

const fn native_route(method: Method, path: PathMatch) -> RouteClaim {
    RouteClaim {
        method: Some(method),
        path,
        gate: Gate::BeforeRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

static NATIVE_CLAIMS: &[RouteClaim] = &[
    native_route(Method::POST, PathMatch::Exact("/api/auth/logout")),
    native_route(Method::DELETE, PathMatch::Template("/api/auth/keys/{}")),
];

impl RouteFamily<FrontDoorState> for NativeRoutes {
    fn name(&self) -> &'static str {
        "lifetime_routes_fixture"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        NATIVE_CLAIMS
    }

    fn serve_claim<'a>(
        &'a self,
        _: &'a FrontDoorState,
        _: SocketAddr,
        _: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async { Err(Response::new(Body::from(r#"{"ok":true}"#))) })
    }
}

struct Setup {
    mode: Mode,
    timing: ChannelTiming,
    direct: bool,
    native_routes: bool,
    /// How long ago the first confined login was made.
    behind: Duration,
    cookies: Option<Arc<SessionCookieVerifier>>,
    resolver: Option<Arc<dyn KeyResolver>>,
}

impl Setup {
    fn new(mode: Mode, timing: ChannelTiming) -> Self {
        Self {
            mode,
            timing,
            direct: false,
            native_routes: false,
            behind: Duration::ZERO,
            cookies: None,
            resolver: None,
        }
    }

    async fn start(self) -> Fixture {
        let Self {
            mode,
            timing,
            direct,
            native_routes,
            behind,
            cookies,
            resolver,
        } = self;
        let warnings = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::WARN)
                .with_ansi(false)
                .with_test_writer()
                .finish(),
        );
        let (send, events) = mpsc::unbounded_channel();
        let (release, gate) = oneshot::channel();
        let family: &'static BridgeFamily = Box::leak(Box::new(BridgeFamily(Mutex::new(Some(
            Arc::new(BridgeProbe {
                events: send,
                gate: tokio::sync::Mutex::new(Some(gate)),
                announce_lifecycle: true,
            }),
        )))));
        let keys = Arc::new(Keys::new());
        let runs = Arc::new(Runs::default());
        let behind = Arc::new(Mutex::new(behind));
        let lag = Arc::clone(&behind);
        let browsers = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(move || {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
            (now - *lag.lock().unwrap()).as_secs_f64()
        })));
        let home = tempfile::tempdir().expect("a temporary fixture home");
        #[cfg(unix)]
        gobby_test_support::credentials::write_capability_signing_key(home.path(), &SIGNING_KEY)
            .expect("write fixture signing key");
        let bridge = SeamBridge::start(|native, backend| {
            let native = match mode {
                Mode::Bridged => native,
                Mode::LegFree => native.with_leg_free(Some(leg_free_settings())),
            };
            let resolver = resolver.unwrap_or_else(|| Arc::clone(&keys) as Arc<dyn KeyResolver>);
            let auth = AuthState::new(
                "seam-lifetime-secret".into(),
                Some(resolver),
                home.path().join("bootstrap.yaml"),
            )
            .expect("fixture authentication state");
            let mut state = FrontDoorState::new(backend, BackendState::Down, Arc::new(auth))
                .with_browser_testing(
                    BrowserTestingOwner::Native,
                    Arc::clone(&browsers),
                    Arc::clone(&runs) as Arc<dyn CapabilityLiveness>,
                );
            state.native_ws = native.with_lifetime_timing(timing);
            state.ws_listener = direct;
            state.session_cookies = cookies;
            state.credential_home = Some(Arc::from(home.path()));
            state.agent_authority = Some(Arc::clone(&runs) as Arc<dyn AgentAuthority>);
            let mut families: Vec<&'static dyn RouteFamily<FrontDoorState>> = vec![family];
            let mut routes = BTreeMap::from([(family.name().to_owned(), RouteBackend::Native)]);
            if native_routes {
                families.push(&NATIVE_ROUTES);
                routes.insert(NATIVE_ROUTES.name().to_owned(), RouteBackend::Native);
            }
            let table = RouteTable::new(&families, &routes, &state);
            FrontDoor::new(state, table)
        })
        .await;
        Fixture {
            mode,
            bridge,
            events,
            release,
            keys,
            runs,
            browsers,
            behind,
            _warnings: warnings,
            _home: home,
        }
    }
}

#[cfg(unix)]
const SIGNING_KEY: [u8; 32] = [43; 32];

fn leg_free_settings() -> Settings {
    serde_json::from_value(json!({
        "max_message_size": 5 * 1024 * 1024,
        "ping_interval": 30,
        "ping_timeout": 10,
    }))
    .expect("valid native WebSocket settings")
}

fn key(seed: u8) -> String {
    api_key_format::encode(&[seed; 32])
}

fn bearer(seed: u8) -> Vec<(&'static str, String)> {
    vec![("authorization", format!("Bearer {}", key(seed)))]
}

fn login(token: &str) -> Vec<(&'static str, String)> {
    vec![("cookie", format!("gobby_session={token}"))]
}

struct Open {
    public: Public,
    leg: Option<Leg>,
    /// The connection hooks ran, so its end runs them too.
    hooked: bool,
}

struct Fixture {
    mode: Mode,
    bridge: SeamBridge,
    events: mpsc::UnboundedReceiver<BridgeEvent>,
    release: oneshot::Sender<()>,
    keys: Arc<Keys>,
    runs: Arc<Runs>,
    browsers: Arc<BrowserTestingRegistry>,
    /// How far the registry's clock runs behind the system clock.
    behind: Arc<Mutex<Duration>>,
    /// Warnings of the server show up in the output of a failed test.
    _warnings: tracing::subscriber::DefaultGuard,
    _home: tempfile::TempDir,
}

impl Fixture {
    /// Opens a socket and stops before its first application frame.
    async fn upgraded(&mut self, headers: &[(&str, String)], confined: bool) -> Open {
        let headers: Vec<_> = headers
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        let (public, leg) = match self.mode {
            Mode::Bridged => {
                let (public, leg) = self
                    .bridge
                    .open(&headers, confined, Some(BRIDGED_WELCOME))
                    .await;
                (public, Some(leg))
            }
            Mode::LegFree => (self.answered(&headers).await, None),
        };
        Open {
            public,
            leg,
            hooked: false,
        }
    }

    /// The upgraded socket, whether or not a private leg opens for it.
    async fn answered(&self, headers: &[(&str, &str)]) -> Public {
        let request =
            upgrade_request("/ws", headers).replace("host: gobby.test", "host: 127.0.0.1");
        let (stream, head, rest) = handshake(self.bridge.address(), request).await;
        assert_eq!(status(&head), 101, "{head}");
        Public::upgraded(stream, head, rest).await
    }

    async fn open(&mut self, headers: &[(&str, String)], confined: bool) -> Open {
        let mut open = self.upgraded(headers, confined).await;
        open.public.text("welcome").await;
        assert_eq!(open.public.text("connect hook").await, CONNECTED_REPLY);
        assert!(matches!(
            self.event("connect event").await,
            BridgeEvent::Connected(_)
        ));
        open.hooked = true;
        open
    }

    fn confined_login(&self, session: &str) -> String {
        let token = self.browsers.mint(
            FIXTURE_USER,
            &AgentClaims {
                kind: "session".into(),
                session_id: session.into(),
                project_id: PROJECT.into(),
                machine_id: MACHINE.into(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 0,
                exp: 0,
            },
        );
        // Made in the past, read at the present time.
        *self.behind.lock().unwrap() = Duration::ZERO;
        token
    }

    async fn event(&mut self, context: &str) -> BridgeEvent {
        crate::native_ws_transport::within(context, self.events.recv())
            .await
            .expect("fixture events")
    }

    /// The socket still has its frames handled.
    async fn alive(&mut self, open: &mut Open, tag: &str) {
        let frame = json!({"type": MESSAGE_TYPE, "tag": tag});
        open.public.send(Message::text(frame.to_string())).await;
        assert_fixture_reply(&mut open.public, tag, tag).await;
        assert!(matches!(
            self.event(tag).await,
            BridgeEvent::Handled(_, MESSAGE_TYPE, _)
        ));
    }

    /// The next thing the client sees is `code`, and everything behind the socket ends.
    async fn ended(&mut self, open: &mut Open, code: u16, context: &str) {
        let context = format!("{:?}: {context}", self.mode);
        let Message::Close(Some(close)) = open.public.next(&context).await else {
            panic!("{context}: expected a close");
        };
        assert_eq!(u16::from(close.code), code, "{context}: {}", close.reason);
        if code == 4401 {
            assert_eq!(close.reason.as_str(), "Authentication required");
        }
        self.settled(open, &context).await;
    }

    /// Waits until the key store was asked more than `before` times.
    async fn asked_past(&self, before: usize) {
        let asked = async {
            while self.keys.asked() <= before {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), asked)
            .await
            .expect("another check");
    }

    async fn settled(&mut self, open: &mut Open, context: &str) {
        if let Some(leg) = &mut open.leg {
            assert!(
                matches!(leg.next(context).await, Message::Close(_)),
                "{context}: the private leg stayed open or got another frame"
            );
        }
        if open.hooked {
            assert_eq!(
                self.event(context).await,
                BridgeEvent::Disconnected(WsDisconnectReason::SocketClose),
                "{context}"
            );
        }
    }

    async fn call(&self, (method, path): (&str, &str)) {
        let mut stream = TcpStream::connect(self.bridge.address())
            .await
            .expect("connect the front door");
        let request = format!(
            "{method} {path} HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
        );
        stream
            .write_all(request.as_bytes())
            .await
            .expect("write the request");
        let mut answer = Vec::new();
        crate::native_ws_transport::within(path, stream.read_to_end(&mut answer))
            .await
            .expect("read the answer");
        let answer = String::from_utf8_lossy(&answer);
        assert_eq!(status(&answer), 200, "{method} {path}: {answer}");
    }
}

#[tokio::test]
async fn a_key_that_is_gone_ends_its_socket_on_both_entries() {
    for mode in MODES {
        for direct in [false, true] {
            let mut setup = Setup::new(mode, channel_timing());
            setup.direct = direct;
            let mut fixture = setup.start().await;
            let mut open = fixture.open(&bearer(1), false).await;
            fixture.alive(&mut open, "before").await;
            fixture.keys.forget(1);
            fixture
                .ended(&mut open, 4401, &format!("direct {direct}"))
                .await;
        }
    }
}

#[tokio::test]
async fn a_key_that_changed_its_owner_or_machine_ends_its_socket() {
    let changes: [fn(&mut KeyIdentity); 2] = [
        |identity| identity.user_id = "another-user".into(),
        |identity| identity.machine_id = "another-machine".into(),
    ];
    for mode in MODES {
        for change in changes {
            let mut fixture = Setup::new(mode, channel_timing()).start().await;
            let mut open = fixture.open(&bearer(1), false).await;
            fixture.keys.change(1, change);
            fixture.ended(&mut open, 4401, "changed key").await;
        }
    }
}

#[tokio::test]
async fn credential_routes_end_the_socket_without_waiting_for_the_period() {
    for mode in MODES {
        for native_routes in [false, true] {
            for route in [LOGOUT, REVOKE] {
                let mut setup = Setup::new(mode, no_period());
                setup.native_routes = native_routes;
                let mut fixture = setup.start().await;
                let mut gone = fixture.open(&bearer(1), false).await;
                let mut kept = fixture.open(&bearer(2), false).await;
                fixture.keys.forget(1);
                fixture.alive(&mut gone, "nothing announced yet").await;
                fixture.call(route).await;
                let context = format!("{route:?}, native {native_routes}");
                fixture.ended(&mut gone, 4401, &context).await;
                fixture.alive(&mut kept, "another key").await;
            }
        }
    }
}

#[tokio::test]
async fn a_confined_login_ends_its_socket_at_logout_at_expiry_and_with_its_run() {
    for mode in MODES {
        // Logout.
        let mut fixture = Setup::new(mode, no_period()).start().await;
        let token = fixture.confined_login(SESSION);
        let mut gone = fixture.open(&login(&token), true).await;
        let other = fixture.confined_login(OTHER_SESSION);
        let mut kept = fixture.open(&login(&other), true).await;
        fixture.browsers.revoke(&token);
        fixture.call(LOGOUT).await;
        fixture.ended(&mut gone, 4401, "logout").await;
        // A confined caller may not send the fixture message; the refusal is an answer.
        kept.public
            .send(Message::text(json!({"type": MESSAGE_TYPE}).to_string()))
            .await;
        assert_eq!(
            kept.public.text("another confined login").await,
            confined_refusal_frame()
        );

        // Expiry: the login lasts one hour and was made 3597 s ago.
        let mut setup = Setup::new(mode, no_period());
        setup.behind = Duration::from_secs(3597);
        let mut fixture = setup.start().await;
        let token = fixture.confined_login(SESSION);
        let mut open = fixture.open(&login(&token), true).await;
        fixture.ended(&mut open, 4401, "expiry").await;

        // The end of the run.
        let mut fixture = Setup::new(mode, channel_timing()).start().await;
        let token = fixture.confined_login(SESSION);
        let mut open = fixture.open(&login(&token), true).await;
        fixture.runs.end(SESSION);
        fixture.ended(&mut open, 4401, "end of the run").await;
    }
}

#[tokio::test]
async fn a_key_that_goes_during_the_upgrade_gets_no_frame_handled() {
    for mode in MODES {
        let mut fixture = Setup::new(mode, no_period()).start().await;
        fixture.keys.last.store(true, Ordering::SeqCst);
        let mut open = fixture.upgraded(&bearer(1), false).await;
        let frame = json!({"type": MESSAGE_TYPE, "tag": "early"});
        open.public.send(Message::text(frame.to_string())).await;
        let close = loop {
            match open.public.next("closed at once").await {
                Message::Close(close) => break close.expect("a close code"),
                Message::Text(text) => {
                    assert!(!text.contains("early"), "{mode:?}: an early frame ran");
                }
                other => panic!("{mode:?}: unexpected frame {other:?}"),
            }
        };
        assert_eq!(u16::from(close.code), 4401, "{mode:?}");
        fixture.settled(&mut open, "closed at once").await;
        while let Ok(event) = fixture.events.try_recv() {
            assert!(
                !matches!(event, BridgeEvent::Handled(..)),
                "{mode:?}: {event:?}"
            );
        }
    }
}

/// The first frame is still in its handler when the credential goes. Nothing behind it
/// runs or reaches the private leg, on the loop or in a queue.
#[tokio::test]
async fn frames_behind_a_running_handler_are_dropped() {
    for mode in MODES {
        for kind in [MESSAGE_TYPE, TERMINAL_ATTACH] {
            let mut fixture = Setup::new(mode, channel_timing()).start().await;
            let mut open = fixture.open(&bearer(1), false).await;
            let frame = |tag: &str, hold: bool| {
                let frame = json!({"type": kind, "terminal_id": "t", "tag": tag, "hold": hold});
                Message::text(frame.to_string())
            };
            open.public.send(frame("first", true)).await;
            assert!(matches!(
                fixture.event("first frame").await,
                BridgeEvent::Handled(..)
            ));
            fixture.keys.forget(1);
            open.public.send(frame("second", false)).await;
            if kind == MESSAGE_TYPE {
                // No native claim: the private leg would get it. Behind a queued handler it
                // may still pass before the credential is known to be gone.
                let relayed = json!({"type": "fixture_unclaimed", "tag": "third"});
                open.public.send(Message::text(relayed.to_string())).await;
            }
            fixture.ended(&mut open, 4401, kind).await;
            // The held handler may already be gone, and then nobody takes the release.
            let _ = fixture.release.send(());
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(
                fixture.events.try_recv().is_err(),
                "{mode:?}: {kind} ran after the end"
            );
        }
    }
}

/// Few enough to queue well before the writer gives up on a client that reads nothing.
const BATCHES: usize = 5;
const FRAMES: usize = 64;

/// A socket with far more output queued than the socket buffers hold, none of it read.
async fn backlogged(mode: Mode) -> (Fixture, Open) {
    let mut fixture = Setup::new(mode, no_period()).start().await;
    let mut open = fixture.open(&bearer(1), false).await;
    let subscribe = json!({"type": "subscribe", "events": ["*"]});
    open.public.send(Message::text(subscribe.to_string())).await;
    open.public.text("subscribed").await;
    // One frame stays below the bound message size.
    let filter = json!({"type": "fixture_bulk"});
    let frame = json!({"type": "fixture_bulk", "filler": "x".repeat(60 * 1024)});
    let frames = vec![frame.to_string(); FRAMES];
    for _ in 0..BATCHES {
        fixture.bridge.publish_batch(&filter, &frames).await;
    }
    (fixture, open)
}

/// The end does not wait for a client that reads nothing.
#[tokio::test]
async fn a_client_that_stopped_reading_is_ended_too() {
    for mode in MODES {
        let (mut fixture, mut open) = backlogged(mode).await;
        fixture.keys.forget(1);
        fixture.call(LOGOUT).await;
        // Sooner than the writer gives up on the client by itself.
        let settled = fixture.settled(&mut open, "client reads nothing");
        tokio::time::timeout(Duration::from_secs(1), settled)
            .await
            .unwrap_or_else(|_| panic!("{mode:?}: the end waited for the client"));
    }
}

#[tokio::test]
async fn queued_output_is_not_delivered_after_the_end() {
    for mode in MODES {
        let (mut fixture, mut open) = backlogged(mode).await;
        fixture.keys.forget(1);
        fixture.call(LOGOUT).await;
        let mut delivered = 0;
        let close = loop {
            match open.public.next("bulk output or the close").await {
                Message::Text(_) => delivered += 1,
                Message::Close(close) => break close.expect("a close code"),
                other => panic!("{mode:?}: unexpected frame {other:?}"),
            }
        };
        assert_eq!(u16::from(close.code), 4401, "{mode:?}");
        assert!(
            delivered < BATCHES * FRAMES,
            "{mode:?}: the whole queue went out"
        );
        fixture.settled(&mut open, "queued output").await;
    }
}

#[tokio::test]
async fn a_live_key_outlasts_many_checks() {
    for mode in MODES {
        let timing = channel_timing();
        let mut fixture = Setup::new(mode, timing).start().await;
        let mut gone = fixture.open(&bearer(1), false).await;
        let mut kept = fixture.open(&bearer(2), false).await;
        fixture.keys.forget(1);
        fixture.ended(&mut gone, 4401, "first key").await;
        let asked = fixture.keys.asked();
        tokio::time::sleep(timing.key_recheck * 5).await;
        assert!(
            fixture.keys.asked() >= asked + 4,
            "{mode:?}: {} checks",
            fixture.keys.asked() - asked
        );
        fixture.alive(&mut kept, "after many checks").await;
    }
}

#[tokio::test]
async fn an_outage_is_tolerated_up_to_its_limit() {
    for mode in MODES {
        for outage in [Answer::Failing, Answer::Silent] {
            let timing = outage_timing();
            let mut fixture = Setup::new(mode, timing).start().await;
            let mut open = fixture.open(&bearer(1), false).await;
            fixture.keys.answer(outage);
            tokio::time::sleep(timing.key_recheck * 2).await;
            fixture.alive(&mut open, "during a short outage").await;
            fixture.keys.answer(Answer::Known);
            tokio::time::sleep(timing.idle_timeout).await;
            fixture.alive(&mut open, "after a short outage").await;
            fixture.keys.answer(outage);
            fixture.ended(&mut open, 1013, "long outage").await;

            // An answer that the key is gone is not an outage.
            fixture.keys.answer(Answer::Known);
            let mut open = fixture.open(&bearer(1), false).await;
            fixture.keys.answer(outage);
            tokio::time::sleep(timing.key_recheck).await;
            fixture.keys.forget(1);
            fixture.keys.answer(Answer::Known);
            fixture.ended(&mut open, 4401, "gone after an outage").await;
        }
    }
}

/// A confined caller may not send the fixture message; the refusal is an answer.
async fn confined_alive(open: &mut Open, context: &str) {
    let frame = json!({"type": MESSAGE_TYPE});
    open.public.send(Message::text(frame.to_string())).await;
    assert_eq!(open.public.text(context).await, confined_refusal_frame());
}

#[tokio::test]
async fn an_unreadable_run_check_is_an_outage_and_not_the_end_of_the_run() {
    for mode in MODES {
        let timing = outage_timing();
        let mut fixture = Setup::new(mode, timing).start().await;
        let token = fixture.confined_login(SESSION);
        let mut open = fixture.open(&login(&token), true).await;
        fixture.runs.outage(true);
        tokio::time::sleep(timing.key_recheck * 2).await;
        confined_alive(&mut open, "during a short outage").await;
        fixture.runs.outage(false);
        tokio::time::sleep(timing.idle_timeout).await;
        confined_alive(&mut open, "after a short outage").await;
        fixture.runs.outage(true);
        fixture.ended(&mut open, 1013, "long outage").await;

        fixture.runs.outage(false);
        let mut open = fixture.open(&login(&token), true).await;
        fixture.runs.outage(true);
        tokio::time::sleep(timing.key_recheck).await;
        fixture.runs.end(SESSION);
        fixture.runs.outage(false);
        fixture
            .ended(&mut open, 4401, "run ended after an outage")
            .await;
    }
}

#[tokio::test]
async fn an_upgrade_without_an_admitted_credential_is_refused_before_any_leg() {
    #[cfg_attr(not(unix), expect(unused_mut))]
    let mut refused = vec![
        ("no credential", vec![]),
        ("unknown bearer", vec![("authorization", "Bearer x".into())]),
        // No verifier is configured, so the lookup of this login fails.
        ("failed login lookup", login("fixture-login")),
    ];
    #[cfg(unix)]
    refused.push((
        "agent bearer",
        vec![("authorization", format!("Bearer {}", agent_token()))],
    ));
    for mode in MODES {
        let mut fixture = Setup::new(mode, channel_timing()).start().await;
        for (case, headers) in &refused {
            let headers: Vec<_> = headers
                .iter()
                .map(|(name, value): &(&str, String)| (*name, value.as_str()))
                .collect();
            let mut public = fixture.answered(&headers).await;
            assert_eq!(
                public.next(case).await,
                Message::Close(Some(CloseFrame {
                    code: CloseCode::from(4401),
                    reason: "Authentication required".into(),
                })),
                "{mode:?}: {case}"
            );
            fixture.bridge.assert_no_leg(case);
            assert!(fixture.events.try_recv().is_err(), "{mode:?}: {case}");
        }

        let mut setup = Setup::new(mode, channel_timing());
        setup.direct = true;
        let mut fixture = setup.start().await;
        for (headers, expected) in [(vec![], 401), (vec![("authorization", "Bearer x")], 403)] {
            let request = upgrade_request("/ws", &headers);
            let (_, head, _) = handshake(fixture.bridge.address(), request).await;
            assert_eq!(status(&head), expected, "{mode:?}: {head}");
            fixture.bridge.assert_no_leg("direct entry");
        }
    }
}

#[cfg(unix)]
fn agent_token() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_secs() as i64;
    gobby_test_support::credentials::mint_agent_token(
        &SIGNING_KEY,
        &gobby_test_support::credentials::AgentTokenClaims {
            session_id: SESSION,
            project_id: PROJECT,
            machine_id: MACHINE,
            iat: now - 60,
            exp: now + 600,
            agent_run_id: None,
            managed_execution_id: None,
            kind: Some("session"),
        },
    )
}

/// The front door and the worker disagree on the caller, or a selector withholds it. The
/// socket has no caller then, and its key still decides how long it lives.
#[tokio::test]
async fn a_socket_without_an_agreed_caller_ends_with_its_key() {
    let mut fixture = Setup::new(Mode::Bridged, channel_timing()).start().await;
    let mut open = fixture.upgraded(&bearer(1), true).await;
    assert_eq!(open.public.text("welcome").await, BRIDGED_WELCOME);
    fixture.keys.forget(1);
    fixture.ended(&mut open, 4401, "disagreement").await;

    for mode in MODES {
        let mut fixture = Setup::new(mode, channel_timing()).start().await;
        let mut headers = bearer(1);
        headers.push(("x-gobby-session-id", SESSION.into()));
        let mut open = match mode {
            Mode::Bridged => {
                let mut open = fixture.upgraded(&headers, false).await;
                assert_eq!(open.public.text("welcome").await, BRIDGED_WELCOME);
                let leg = open.leg.as_ref().expect("a private leg");
                assert!(leg.header("x-gobby-session-id").is_empty());
                open
            }
            Mode::LegFree => {
                let mut open = fixture.upgraded(&headers, false).await;
                open.public.text("welcome").await;
                open.public.text("connect hook").await;
                open.hooked = true;
                let expected = Caller::ApiKey {
                    user_id: FIXTURE_USER.into(),
                    machine_id: FIXTURE_MACHINE.into(),
                    key_id: "fixture-key-1".into(),
                };
                assert_eq!(
                    fixture.event("connect event").await,
                    BridgeEvent::Connected(expected)
                );
                open
            }
        };
        fixture.keys.forget(1);
        fixture.ended(&mut open, 4401, "session selector").await;
    }
}

/// Rows in an isolated run database, changed behind the daemon's back.
struct Rows {
    run: Option<gobby_test_support::database::RunDatabase>,
    client: Option<Arc<Mutex<postgres::Client>>>,
    pool: Arc<Pool>,
}

impl Rows {
    async fn start() -> Option<Self> {
        let (run, client) = tokio::task::spawn_blocking(run_database)
            .await
            .expect("start the run database")?;
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-lifetime-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("isolated pool");
        Some(Self {
            run: Some(run),
            client: Some(Arc::new(Mutex::new(client))),
            pool: Arc::new(pool),
        })
    }

    async fn change(&self, change: impl FnOnce(&mut postgres::Client) + Send + 'static) {
        let client = Arc::clone(self.client.as_ref().expect("the row client"));
        tokio::task::spawn_blocking(move || change(&mut client.lock().unwrap()))
            .await
            .expect("change the rows");
    }

    async fn run(&self, sql: String) {
        self.change(move |client| client.batch_execute(&sql).expect("change the rows"))
            .await;
    }

    async fn login(&self, token: &'static str, offset: &'static str) {
        self.change(move |client| insert_session(client, token, offset))
            .await;
    }

    async fn key(&self, seed: u8) {
        let hash = api_key_format::hash(&key(seed));
        self.run(format!(
            "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{OWNER}', 'owner@example.test', 'Owner', 'fixture') \
                 ON CONFLICT DO NOTHING; \
             INSERT INTO machines (id, hostname, owner_user_id) \
                 VALUES ('{MACHINE}', 'lifetime-fixture', '{OWNER}') ON CONFLICT DO NOTHING; \
             INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label) \
                 VALUES ('{KEY_ID}', '{USER}', '{MACHINE}', '{hash}', 'hint', 'fixture');"
        ))
        .await;
    }

    fn setup(&self, mode: Mode, timing: ChannelTiming) -> Setup {
        let mut setup = Setup::new(mode, timing);
        setup.cookies = Some(Arc::new(SessionCookieVerifier::new(Arc::clone(&self.pool))));
        setup.resolver = Some(Arc::new(PostgresKeyResolver::new(Arc::clone(&self.pool))));
        setup
    }
}

/// The database clients block, so they may not be dropped on a runtime thread, which is where
/// a failing test drops them.
impl Drop for Rows {
    fn drop(&mut self) {
        let owned = (self.client.take(), self.run.take());
        let _ = std::thread::spawn(move || drop(owned)).join();
    }
}

fn forget_login(token: &str) -> String {
    format!("DELETE FROM auth_sessions WHERE token_hash = encode(sha256('{token}'::bytea), 'hex')")
}

#[tokio::test]
async fn a_login_ends_its_socket_at_logout_and_when_its_row_goes() {
    let Some(rows) = Rows::start().await else {
        return;
    };
    for mode in MODES {
        rows.login("kept-login", "1 hour").await;
        rows.login("logout-login", "1 hour").await;
        let mut fixture = rows.setup(mode, no_period()).start().await;
        let mut kept = fixture.open(&login("kept-login"), false).await;
        let mut open = fixture.open(&login("logout-login"), false).await;
        rows.run(forget_login("logout-login")).await;
        fixture.call(LOGOUT).await;
        fixture.ended(&mut open, 4401, "logout").await;
        fixture.alive(&mut kept, "same user, another login").await;

        rows.login("row-login", "1 hour").await;
        let mut fixture = rows.setup(mode, channel_timing()).start().await;
        let mut open = fixture.open(&login("row-login"), false).await;
        rows.run(forget_login("row-login")).await;
        fixture.ended(&mut open, 4401, "row gone").await;
        rows.run(forget_login("kept-login")).await;
    }
}

#[tokio::test]
async fn a_login_ends_its_socket_at_expiry_with_or_without_the_database() {
    let Some(rows) = Rows::start().await else {
        return;
    };
    for mode in MODES {
        for locked in [false, true] {
            rows.login("short-login", "3 seconds").await;
            let mut fixture = rows.setup(mode, no_period()).start().await;
            let mut open = fixture.open(&login("short-login"), false).await;
            fixture.alive(&mut open, "before expiry").await;
            if locked {
                rows.run("BEGIN; LOCK TABLE auth_sessions IN ACCESS EXCLUSIVE MODE".into())
                    .await;
            }
            fixture
                .ended(
                    &mut open,
                    4401,
                    &format!("expiry, database locked {locked}"),
                )
                .await;
            if locked {
                rows.run("ROLLBACK".into()).await;
            }
            rows.run(forget_login("short-login")).await;
        }
    }
}

#[tokio::test]
async fn a_login_outlasts_a_short_database_outage_and_not_a_long_one() {
    const LOCK: &str = "BEGIN; LOCK TABLE auth_sessions IN ACCESS EXCLUSIVE MODE";
    let Some(rows) = Rows::start().await else {
        return;
    };
    for mode in MODES {
        let timing = outage_timing();
        rows.login("outage-login", "1 hour").await;
        let mut fixture = rows.setup(mode, timing).start().await;
        let mut open = fixture.open(&login("outage-login"), false).await;
        rows.run(LOCK.into()).await;
        tokio::time::sleep(timing.key_recheck * 2).await;
        fixture.alive(&mut open, "during a short outage").await;
        rows.run("ROLLBACK".into()).await;
        tokio::time::sleep(timing.idle_timeout).await;
        fixture.alive(&mut open, "after a short outage").await;
        rows.run(LOCK.into()).await;
        fixture.ended(&mut open, 1013, "long outage").await;
        rows.run("ROLLBACK".into()).await;
        rows.run(forget_login("outage-login")).await;
    }
}

#[tokio::test]
async fn a_revoked_key_row_and_a_deleted_user_end_their_sockets() {
    let Some(rows) = Rows::start().await else {
        return;
    };
    rows.key(1).await;
    for mode in MODES {
        let mut fixture = rows.setup(mode, channel_timing()).start().await;
        let mut open = fixture.open(&bearer(1), false).await;
        rows.run("UPDATE api_keys SET revoked_at = now()".into())
            .await;
        fixture.ended(&mut open, 4401, "revoked row").await;
        rows.run("UPDATE api_keys SET revoked_at = NULL".into())
            .await;
    }
    rows.login("user-login", "1 hour").await;
    let mut opened = Vec::new();
    for mode in MODES {
        let mut fixture = rows.setup(mode, channel_timing()).start().await;
        let by_key = fixture.open(&bearer(1), false).await;
        let mut by_login = rows.setup(mode, channel_timing()).start().await;
        let open = by_login.open(&login("user-login"), false).await;
        opened.push((fixture, by_key, "deleted user, key"));
        opened.push((by_login, open, "deleted user, login"));
    }
    rows.run(format!("DELETE FROM users WHERE id = '{USER}'"))
        .await;
    for (mut fixture, mut open, context) in opened {
        fixture.ended(&mut open, 4401, context).await;
    }
}

#[tokio::test]
async fn a_failed_check_after_a_logout_is_repeated_soon() {
    for mode in MODES {
        for outage in [Answer::Failing, Answer::Silent] {
            let mut fixture = Setup::new(mode, no_period_silent()).start().await;
            let mut open = fixture.open(&bearer(1), false).await;
            fixture.alive(&mut open, "before the logout").await;
            let before = fixture.keys.asked();
            fixture.keys.answer(outage);
            fixture.keys.forget(1);
            fixture.call(LOGOUT).await;
            fixture.asked_past(before).await;
            fixture.keys.answer(Answer::Known);
            fixture.ended(&mut open, 4401, "repeated check").await;
        }
    }
}

#[tokio::test]
async fn a_failed_first_check_is_repeated_soon_and_finds_the_expiry() {
    for mode in MODES {
        // The login lasts one hour and was made 3597 s ago.
        let mut setup = Setup::new(mode, no_period());
        setup.behind = Duration::from_secs(3597);
        let mut fixture = setup.start().await;
        let token = fixture.confined_login(SESSION);
        // The upgrade gets the last answer, so the socket's first check fails.
        fixture.runs.last.store(true, Ordering::SeqCst);
        let mut open = fixture.open(&login(&token), true).await;
        fixture.runs.outage(false);
        fixture.ended(&mut open, 4401, "expiry").await;
    }
}

#[tokio::test]
async fn an_outage_after_a_logout_is_tolerated_no_longer_than_any_other() {
    for mode in MODES {
        for outage in [Answer::Failing, Answer::Silent] {
            let timing = ChannelTiming {
                idle_timeout: outage_timing().idle_timeout,
                ..no_period_silent()
            };
            let mut fixture = Setup::new(mode, timing).start().await;
            let mut open = fixture.open(&bearer(1), false).await;
            fixture.alive(&mut open, "before the logout").await;
            let before = fixture.keys.asked();
            fixture.keys.answer(outage);
            fixture.call(LOGOUT).await;
            fixture.ended(&mut open, 1013, "long outage").await;
            assert!(
                fixture.keys.asked() > before + 1,
                "{mode:?}: the check was not repeated"
            );
        }
    }
}

#[tokio::test]
async fn a_failed_periodic_check_waits_for_the_next_period() {
    for mode in MODES {
        let timing = ChannelTiming {
            key_recheck: Duration::from_secs(4),
            ..no_period()
        };
        let mut fixture = Setup::new(mode, timing).start().await;
        let mut open = fixture.open(&bearer(1), false).await;
        fixture.alive(&mut open, "before the logout").await;
        // An answered logout check owes nothing any more.
        let before = fixture.keys.asked();
        fixture.call(LOGOUT).await;
        fixture.asked_past(before).await;
        let before = fixture.keys.asked();
        fixture.keys.answer(Answer::Failing);
        fixture.asked_past(before).await;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(fixture.keys.asked(), before + 1, "{mode:?}");
        fixture.alive(&mut open, "after a failed check").await;
    }
}
