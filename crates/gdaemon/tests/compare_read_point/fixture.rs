//! Isolated PostgreSQL and front-door peers for the Compare read-point tests.

use super::super::{JSON, common, log_path, records, reply};
use crate::fixture_database::empty_database;
use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, Request};
use axum::http::request::Parts;
use axum::http::{Method, Response, StatusCode};
use axum::routing::{get, post};
use bytes::Bytes;
use gobby_core::admission::{self, Admission, AgentClaims, BrowserScope, Caller, ObjectScope};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, ProxiedCheck, ReadPoint, ReadPointUnavailable, RouteFamily,
};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::browser_testing::{LocalAddress, ObservedPeer};
use gobby_daemon::front_door::compare::CompareLog;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_test_support::database::RunDatabase;
use http_body_util::BodyExt;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_postgres::{Client, NoTls};

pub(super) const FAMILY: &str = "read-point-fixture";
pub(super) const PROJECT: &str = "project-a";
const FOREIGN_PROJECT: &str = "project-b";
pub(super) const ITEM: &str = "/api/read-point/items/seed";
pub(super) const FOREIGN: &str = "/api/read-point/items/foreign";
pub(super) const PUBLIC: &str = "/api/health";
pub(super) const DECLINED: &str = "/api/read-point/declined";
pub(super) const UNSCOPED: &str = "/api/read-point/unscoped";
pub(super) const WRITE: &str = "/api/read-point/write";
pub(super) const BEFORE: &str = r#"{"value":"payload-sentinel-before"}"#;
pub(super) const AFTER: &str = r#"{"value":"payload-sentinel-after"}"#;
pub(super) const FOREIGN_BODY: &str = r#"{"value":"payload-sentinel-foreign"}"#;
pub(super) const ACK: &str = r#"{"committed":true}"#;
const ERROR: &str = "probe-error-sentinel";
pub(super) const REVISION: i64 = 6_314_192_718;

#[derive(Clone, Copy, Default)]
pub(super) enum ProbeMode {
    #[default]
    Stable,
    Off,
    Error,
    PanicOnCall,
    PanicInFuture,
    MissingSecond,
}

#[derive(Clone, Copy, Default)]
pub(super) enum NativeMode {
    #[default]
    Reply,
    BrokenBody,
    Panic,
}

#[derive(Clone, Copy)]
pub(super) enum Write {
    Update,
    Delete,
    InsertTransient,
    DeleteTransient,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Event {
    ProbeCall,
    Sample {
        project: String,
        object: String,
        verified_cookie: bool,
        revision: i64,
    },
    NativeRead,
    NativeBody,
    ProxyRead,
    WriteCommitted,
    ProxyWrite,
    VerifyWrite,
    NativeWrite,
}

#[derive(Clone)]
pub(super) struct Projection {
    pub(super) revision: i64,
    pub(super) body: Option<String>,
}

#[derive(Default)]
pub(super) struct Options {
    pub(super) probe: ProbeMode,
    pub(super) native: NativeMode,
    pub(super) barrier: bool,
    pub(super) equal_replies: bool,
    pub(super) cache: bool,
    pub(super) proxy_down: bool,
}

pub(super) struct Fixture {
    db: Client,
    writer: tokio::sync::Mutex<Client>,
    options: Options,
    cached: Mutex<Option<Projection>>,
    events: Mutex<Vec<Event>>,
    native_read: Notify,
    proxy_can_read: Notify,
    can_finish: Notify,
}

impl Fixture {
    async fn new(url: &str, options: Options) -> Self {
        let db = connect(url).await;
        db.batch_execute(
            "CREATE TABLE revision (project text PRIMARY KEY, value bigint NOT NULL);
             CREATE TABLE item (
                 project text NOT NULL, id text NOT NULL, payload text NOT NULL,
                 PRIMARY KEY (project, id)
             );",
        )
        .await
        .expect("create isolated fixture tables");
        for (project, revision, id, body) in [
            (PROJECT, REVISION, "seed", BEFORE),
            (FOREIGN_PROJECT, REVISION + 100, "foreign", FOREIGN_BODY),
        ] {
            db.execute(
                "INSERT INTO revision VALUES ($1, $2)",
                &[&project, &revision],
            )
            .await
            .expect("seed project revision");
            db.execute(
                "INSERT INTO item VALUES ($1, $2, $3)",
                &[&project, &id, &body],
            )
            .await
            .expect("seed project item");
        }
        let writer = tokio::sync::Mutex::new(connect(url).await);
        let fixture = Self {
            db,
            writer,
            options,
            cached: Mutex::default(),
            events: Mutex::default(),
            native_read: Notify::new(),
            proxy_can_read: Notify::new(),
            can_finish: Notify::new(),
        };
        if fixture.options.cache {
            fixture.refresh().await;
        }
        fixture
    }

    pub(super) async fn select(&self, project: &str, object: &str) -> Projection {
        let row = self
            .db
            .query_one(
                "SELECT revision.value, item.payload FROM revision
                 LEFT JOIN item ON item.project = revision.project AND item.id = $2
                 WHERE revision.project = $1",
                &[&project, &object],
            )
            .await
            .expect("read a single project's revision and object");
        Projection {
            revision: row.get(0),
            body: row.get(1),
        }
    }

    pub(super) async fn refresh(&self) {
        let projection = self.select(PROJECT, "seed").await;
        *self.cached.lock().expect("cache") = Some(projection);
    }

    pub(super) async fn projection(&self, project: &str, object: &str) -> Projection {
        let cached = self.cached.lock().expect("cache").clone();
        match cached {
            Some(cached) => cached,
            None => self.select(project, object).await,
        }
    }

    pub(super) async fn write(&self, change: Write) {
        let mut writer = self.writer.lock().await;
        let transaction = writer.transaction().await.expect("begin fixture write");
        let revision: i64 = transaction
            .query_one(
                "SELECT value FROM revision WHERE project = $1 FOR UPDATE",
                &[&PROJECT],
            )
            .await
            .expect("lock project revision")
            .get(0);
        let affected = match change {
            Write::Update => {
                transaction
                    .execute(
                        "UPDATE item SET payload = $2 WHERE project = $1 AND id = 'seed'",
                        &[&PROJECT, &AFTER],
                    )
                    .await
            }
            Write::Delete => {
                transaction
                    .execute(
                        "DELETE FROM item WHERE project = $1 AND id = 'seed'",
                        &[&PROJECT],
                    )
                    .await
            }
            Write::InsertTransient => {
                transaction
                    .execute(
                        "INSERT INTO item VALUES ($1, 'transient', $2)",
                        &[&PROJECT, &AFTER],
                    )
                    .await
            }
            Write::DeleteTransient => {
                transaction
                    .execute(
                        "DELETE FROM item WHERE project = $1 AND id = 'transient'",
                        &[&PROJECT],
                    )
                    .await
            }
        }
        .expect("change fixture row");
        assert_eq!(affected, 1);
        transaction
            .execute(
                "UPDATE revision SET value = $2 WHERE project = $1",
                &[&PROJECT, &(revision + 1)],
            )
            .await
            .expect("advance the locked revision");
        transaction.commit().await.expect("commit fixture write");
        self.note(Event::WriteCommitted);
    }

    fn note(&self, event: Event) {
        self.events.lock().expect("fixture events").push(event);
    }

    pub(super) fn events(&self) -> Vec<Event> {
        self.events.lock().expect("fixture events").clone()
    }
}

async fn connect(url: &str) -> Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls)
        .await
        .expect("connect to isolated fixture database");
    tokio::spawn(connection);
    client
}

struct Selector {
    project: String,
    object: String,
}

/// Both native reading and the probe derive confinement from the admitted caller.
fn parse_selector(parts: &Parts) -> Selector {
    let project = match admission::of(parts) {
        Admission::Admitted(Caller::BrowserConfined(scope)) => scope.project_id.clone(),
        _ => PROJECT.to_owned(),
    };
    let object = parts
        .uri
        .path()
        .strip_prefix("/api/read-point/items/")
        .unwrap_or("seed")
        .to_owned();
    Selector { project, object }
}

struct Family(Weak<Fixture>);

impl Family {
    /// The family's read-point probe, attached as the `RouteFamily::read_point` override.
    fn probe(&self, parts: &Parts) -> Option<BoxFut<'_, Result<ReadPoint, ReadPointUnavailable>>> {
        let fixture = self.0.upgrade().expect("live fixture");
        let calls = {
            let mut events = fixture.events.lock().expect("fixture events");
            events.push(Event::ProbeCall);
            events
                .iter()
                .filter(|event| **event == Event::ProbeCall)
                .count()
        };
        match fixture.options.probe {
            ProbeMode::Off => return None,
            ProbeMode::PanicOnCall => panic!("{ERROR}"),
            ProbeMode::MissingSecond if calls == 2 => return None,
            _ => {}
        }
        let Selector { project, object } = parse_selector(parts);
        let verified_cookie = matches!(
            admission::of(parts),
            Admission::Admitted(Caller::BrowserConfined(_))
        ) && matches!(
            parts.extensions.get::<VerifiedCredential>(),
            Some(VerifiedCredential::BrowserConfinedCookie(_))
        );
        Some(Box::pin(async move {
            match fixture.options.probe {
                ProbeMode::Error => return Err(ReadPointUnavailable),
                ProbeMode::PanicInFuture => panic!("{ERROR}"),
                _ => {}
            }
            let revision = fixture.projection(&project, &object).await.revision;
            fixture.note(Event::Sample {
                project,
                object,
                verified_cookie,
                revision,
            });
            Ok(ReadPoint::new(vec![revision]))
        }))
    }
}

impl BrowserScope for Family {
    fn object_scope(&self, _method: &Method, path: &str) -> Option<ObjectScope> {
        (path != UNSCOPED).then_some(ObjectScope::Object {
            kind: "fixture-item",
        })
    }
}

impl RouteFamily<FrontDoorState> for Family {
    fn name(&self) -> &'static str {
        FAMILY
    }

    fn read_point(
        &self,
        parts: &Parts,
    ) -> Option<BoxFut<'_, Result<ReadPoint, ReadPointUnavailable>>> {
        self.probe(parts)
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/read-point", PUBLIC]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
            .route("/api/read-point/items/{id}", get(native_read))
            .route(PUBLIC, get(native_read))
            .route(UNSCOPED, get(native_read))
            .route(WRITE, post(native_write))
            .layer(Extension(self.0.upgrade().expect("live fixture")))
    }

    fn claims(&self, parts: &Parts) -> bool {
        parts.uri.path() != DECLINED
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(self)
    }

    fn check_proxied<'a>(
        &'a self,
        _parts: &'a Parts,
        _request: &'a [u8],
        status: StatusCode,
        response: &'a [u8],
    ) -> BoxFut<'a, ProxiedCheck> {
        self.0
            .upgrade()
            .expect("live fixture")
            .note(Event::VerifyWrite);
        Box::pin(async move {
            if status == StatusCode::CREATED && response == ACK.as_bytes() {
                ProxiedCheck::Verified
            } else {
                ProxiedCheck::Mismatch("fixture did not acknowledge commit".into())
            }
        })
    }
}

async fn native_read(
    Extension(fixture): Extension<Arc<Fixture>>,
    request: Request,
) -> Response<Body> {
    let (parts, _) = request.into_parts();
    let Selector { project, object } = parse_selector(&parts);
    let projection = fixture.projection(&project, &object).await;
    fixture.note(Event::NativeRead);
    if fixture.options.barrier {
        fixture.native_read.notify_one();
        fixture.can_finish.notified().await;
    }
    match fixture.options.native {
        NativeMode::BrokenBody => {
            let body = Body::from_stream(futures_util::stream::iter([Err::<Bytes, _>(
                io::Error::other("fixture native body failed"),
            )]));
            return Response::new(body);
        }
        NativeMode::Panic => panic!("fixture native handler failed"),
        NativeMode::Reply => {}
    }
    // Public requests deliberately exercise the unauthenticated (probe-off) case.
    if parts.uri.path() == PUBLIC || fixture.options.equal_replies {
        return native_reply(&fixture, &parts.method, BEFORE.to_owned());
    }
    match admission::scoped_get(&parts, || async {
        Ok::<_, io::Error>(projection.body.map(|body| (body, Some(project))))
    })
    .await
    {
        Ok(body) => native_reply(&fixture, &parts.method, body.into_inner()),
        Err(refusal) => refusal.into_response(),
    }
}

fn native_reply(fixture: &Arc<Fixture>, method: &Method, text: String) -> Response<Body> {
    let fixture = Arc::clone(fixture);
    let body = if method == Method::HEAD {
        Body::empty()
    } else {
        Body::from_stream(futures_util::stream::once(async move {
            fixture.note(Event::NativeBody);
            Ok::<_, io::Error>(Bytes::from(text))
        }))
    };
    json_reply(StatusCode::OK, body)
}

async fn native_write(Extension(fixture): Extension<Arc<Fixture>>) -> StatusCode {
    fixture.note(Event::NativeWrite);
    StatusCode::INTERNAL_SERVER_ERROR
}

fn json_reply(status: StatusCode, body: Body) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("content-type", JSON)
        .body(body)
        .expect("fixture response")
}

async fn proxy_handler(
    Extension(fixture): Extension<Arc<Fixture>>,
    request: Request,
) -> Response<Body> {
    if request.method() == Method::POST {
        fixture.note(Event::ProxyWrite);
        fixture.write(Write::Update).await;
        return reply(StatusCode::CREATED, JSON, ACK);
    }
    if fixture.options.barrier {
        fixture.proxy_can_read.notified().await;
    }
    let (project, object) = if request.uri().path() == FOREIGN {
        (FOREIGN_PROJECT, "foreign")
    } else {
        (PROJECT, "seed")
    };
    let projection = fixture.projection(project, object).await;
    fixture.note(Event::ProxyRead);
    if fixture.options.barrier {
        fixture.can_finish.notify_one();
    }
    let payload = if fixture.options.equal_replies || request.uri().path() == PUBLIC {
        BEFORE.to_owned()
    } else {
        projection.body.unwrap_or_default()
    };
    let body = if request.method() == Method::HEAD {
        Body::empty()
    } else {
        Body::from(payload)
    };
    json_reply(StatusCode::OK, body)
}

struct FixtureKey(String);

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok((hash == self.0).then(|| KeyIdentity {
                user_id: "fixture-user".into(),
                machine_id: "fixture-machine".into(),
                key_id: "fixture-key".into(),
            }))
        })
    }
}

struct Live;

impl CapabilityLiveness for Live {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

pub(super) struct Harness {
    family: &'static Family,
    pub(super) fixture: Arc<Fixture>,
    state: FrontDoorState,
    bearer: String,
    cookie: String,
    home: TempDir,
    peer: JoinHandle<()>,
    _database: RunDatabase,
}

impl Harness {
    pub(super) async fn new(options: Options) -> Self {
        let database =
            empty_database().expect("the protected test hub is required for read points");
        let fixture = Arc::new(Fixture::new(database.url(), options).await);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind Python peer");
        let target = if fixture.options.proxy_down {
            common::refused_addr().await
        } else {
            listener.local_addr().expect("Python peer address")
        };
        let router = Router::new()
            .fallback(proxy_handler)
            .layer(Extension(fixture.clone()));
        let peer = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve Python peer");
        });
        let key = api_key_format::generate();
        let resolver = Arc::new(FixtureKey(api_key_format::hash(&key)));
        let auth = Arc::new(
            AuthState::new(
                "fixture-front-door".into(),
                Some(resolver),
                Default::default(),
            )
            .expect("test authentication"),
        );
        let home = tempfile::tempdir().expect("fixture home");
        let registry = Arc::new(BrowserTestingRegistry::new());
        let cookie = registry.mint(
            "fixture-user",
            &AgentClaims {
                kind: "session".into(),
                session_id: "fixture-session".into(),
                project_id: PROJECT.into(),
                machine_id: "fixture-machine".into(),
                agent_run_id: None,
                managed_execution_id: None,
                iat: 0,
                exp: 0,
            },
        );
        let mut state = FrontDoorState::new(target, BackendState::Down, auth).with_browser_testing(
            BrowserTestingOwner::Native,
            registry,
            Arc::new(Live),
        );
        state.compare_log = Some(Arc::new(
            CompareLog::open(home.path()).expect("compare log"),
        ));
        // RouteTable holds a static family. The leaked handle owns no fixture or database.
        let family = Box::leak(Box::new(Family(Arc::downgrade(&fixture))));
        Self {
            family,
            fixture,
            state,
            bearer: format!("Bearer {key}"),
            cookie: format!("gobby_session={cookie}"),
            home,
            peer,
            _database: database,
        }
    }

    pub(super) async fn request(
        &self,
        backend: RouteBackend,
        method: Method,
        path: &str,
        credential: Credential,
    ) -> (StatusCode, Bytes) {
        let routes = BTreeMap::from([(FAMILY.to_owned(), backend)]);
        let table = RouteTable::new(&[self.family], &routes, &self.state);
        let mut request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1")
            .extension(ObservedPeer(SocketAddr::from(([127, 0, 0, 1], 45001))))
            .extension(LocalAddress(SocketAddr::from(([127, 0, 0, 1], 45002))));
        request = match credential {
            Credential::Key => request.header("authorization", &self.bearer),
            Credential::Confined => request.header("cookie", &self.cookie),
            Credential::None => request,
        };
        let mut request = request.body(Body::empty()).expect("fixture request");
        self.state
            .auth
            .authenticate(&mut request)
            .await
            .expect("authenticate fixture request");
        let response = tokio::time::timeout(common::TIMEOUT, table.dispatch(&self.state, request))
            .await
            .expect("dispatch fixture request");
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("response body")
            .to_bytes();
        (status, body)
    }

    pub(super) async fn compare(&self, method: Method, path: &str) -> (StatusCode, Bytes) {
        self.request(RouteBackend::Compare, method, path, Credential::Key)
            .await
    }

    pub(super) async fn between_reads<F>(&self, method: Method, change: F) -> (StatusCode, Bytes)
    where
        F: Future<Output = ()>,
    {
        let (answer, ()) = tokio::time::timeout(common::TIMEOUT, async {
            tokio::join!(self.compare(method, ITEM), async {
                self.fixture.native_read.notified().await;
                change.await;
                if self.fixture.options.proxy_down {
                    self.fixture.can_finish.notify_one();
                } else {
                    self.fixture.proxy_can_read.notify_one();
                }
            })
        })
        .await
        .expect("native read, committed operation, and proxy read finish");
        answer
    }

    pub(super) fn log(&self) -> Vec<Value> {
        records(self.home.path())
    }

    pub(super) fn assert_private_log(&self) {
        let raw = std::fs::read_to_string(log_path(self.home.path())).expect("read JSONL");
        for sentinel in [
            "payload-sentinel",
            ERROR,
            &REVISION.to_string(),
            &(REVISION + 1).to_string(),
            &(REVISION + 2).to_string(),
            &(REVISION + 100).to_string(),
        ] {
            assert!(
                !raw.contains(sentinel),
                "private fixture content entered JSONL"
            );
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.peer.abort();
    }
}

#[derive(Clone, Copy)]
pub(super) enum Credential {
    Key,
    Confined,
    None,
}
