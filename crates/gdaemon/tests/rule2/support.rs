#![cfg(unix)]

use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::AgentClaims;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::mcp::ToolRegistry;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::external::ExternalBackend;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_test_support::credentials::write_capability_signing_key;
use gobby_test_support::database::RunDatabase;
use gobby_workflows::registry::{AgentMcpInventoryReader, contribute_with_agent_inventory};
use serde_json::Value;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::{mpsc, oneshot};
use tokio_postgres::{AsyncMessage, Client, NoTls};

use crate::common::rest_fixture::{EveryAgentLive, SIGNING_KEY, agent_bearer};
use crate::fixture_database;

const NOW: i64 = 1_800_000_000;
const USER: &str = "2a400000-0000-4000-8000-000000000001";
const MACHINE: &str = "2a400000-0000-4000-8000-000000000002";
const REVISION_FENCE: &str = "rule2-test-fence";

struct FixtureKey;

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, _digest: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: USER.into(),
                key_id: "rule-registry-fixture".into(),
                machine_id: MACHINE.into(),
            }))
        })
    }
}

struct LiveFixture;

impl CapabilityLiveness for LiveFixture {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

#[derive(Default)]
struct PublishedFrames(Mutex<Vec<Value>>);

impl FramePublisher for PublishedFrames {
    fn publish_frames(&self, event: &Value, _frames: Vec<String>) -> Result<(), PublishRefused> {
        self.0
            .lock()
            .map_err(|_| PublishRefused)?
            .push(event.clone());
        Ok(())
    }
}

pub struct Reply {
    pub status: u16,
    pub body: Value,
    pub raw: Vec<u8>,
}

pub fn delayed_file_runtime() -> Result<Runtime> {
    Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .context("build runtime for delayed file effects")
}

pub async fn delay_first_file_effect<T>(
    delayed: &Runtime,
    older: impl Future<Output = T>,
    newer: impl Future<Output = Result<()>>,
) -> Result<T> {
    // Occupy the older call's blocking worker until the newer export finishes.
    let (started, ready) = oneshot::channel();
    let (release, blocked) = oneshot::channel::<()>();
    let worker = delayed.spawn_blocking(move || {
        let _ = started.send(());
        let _ = blocked.blocking_recv();
    });
    ready.await?;

    let mut older = std::pin::pin!(older);
    let older = poll_fn(|cx| {
        let _entered = delayed.enter();
        older.as_mut().poll(cx)
    });
    let newer = async {
        let result = newer.await;
        drop(release);
        result
    };
    let (older, newer) = tokio::join!(older, newer);
    newer?;
    worker.await?;
    Ok(older)
}

pub struct RevisionWatch {
    client: Client,
    pending: mpsc::UnboundedReceiver<String>,
    connection: tokio::task::JoinHandle<()>,
}

impl RevisionWatch {
    pub async fn next_revision(&mut self) -> Result<String> {
        tokio::time::timeout(Duration::from_secs(5), self.pending.recv())
            .await
            .context("waiting for a committed definition revision")?
            .context("revision listener disconnected")
    }

    pub async fn through_fence(&mut self) -> Result<Vec<String>> {
        self.client
            .execute(
                "SELECT pg_notify('gobby_definition_revisions', $1)",
                &[&REVISION_FENCE],
            )
            .await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut received = Vec::new();
            while let Some(payload) = self.pending.recv().await {
                if payload == REVISION_FENCE {
                    return Ok(received);
                }
                received.push(payload);
            }
            anyhow::bail!("revision listener disconnected before the fence");
        })
        .await
        .context("waiting for revision delivery fence")?
    }
}

impl Drop for RevisionWatch {
    fn drop(&mut self) {
        self.connection.abort();
    }
}

pub(super) struct InventoryPolicy;

impl PreDispatch for InventoryPolicy {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        panic!("agent evaluation fixture must not dispatch an external tool")
    }
}

pub struct Fixture {
    pub pool: Arc<Pool>,
    pub registry: ToolRegistry,
    door: FrontDoor,
    browser: Arc<BrowserTestingRegistry>,
    peer: SocketAddr,
    backend_attempts: Arc<AtomicUsize>,
    frames: Arc<PublishedFrames>,
    backend: tokio::task::JoinHandle<()>,
    _inventory_owner: Option<Client>,
    _home: tempfile::TempDir,
    _run: RunDatabase,
}

impl Fixture {
    pub async fn open() -> Result<Self> {
        Self::open_with_agent_inventory(None).await
    }

    pub async fn open_with_agent_inventory(
        inventory: Option<Arc<dyn AgentMcpInventoryReader>>,
    ) -> Result<Self> {
        Self::open_with_inventory_mode(inventory, None, std::convert::identity).await
    }

    pub async fn open_with_external_inventory() -> Result<Self> {
        Self::open_with_external_inventory_timeout(Duration::from_secs(30)).await
    }

    pub async fn open_with_external_inventory_timeout(timeout: Duration) -> Result<Self> {
        Self::open_with_inventory_mode(None, Some(timeout), std::convert::identity).await
    }

    #[cfg(feature = "mcp-fixture")]
    pub async fn open_with_external_inventory_budgets(
        timeout: Duration,
        discovery_budget: Duration,
    ) -> Result<Self> {
        Self::open_with_inventory_mode(None, Some(timeout), |backend| {
            backend.with_inventory_fixture_budget(discovery_budget)
        })
        .await
    }

    async fn open_with_inventory_mode(
        inventory: Option<Arc<dyn AgentMcpInventoryReader>>,
        external_inventory: Option<Duration>,
        configure_external: impl FnOnce(ExternalBackend) -> ExternalBackend,
    ) -> Result<Self> {
        let run = tokio::task::spawn_blocking(fixture_database::ready_database)
            .await?
            .context("RULE-2 replay requires the isolated PostgreSQL test hub")?;
        ensure!(
            run.name().is_some(),
            "RULE-2 requires a disposable database"
        );
        let home = tempfile::tempdir()?;
        // The export walker refuses symlink ancestors, including macOS's /var alias.
        let export_home = home
            .path()
            .canonicalize()
            .context("canonical fixture home")?;
        write_capability_signing_key(home.path(), &SIGNING_KEY)?;
        let pool = Arc::new(Pool::build(
            run.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-rule-registry-replay".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let backend_addr = listener.local_addr()?;
        let backend_attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&backend_attempts);
        let fallback = axum::Router::new().fallback(move |_: bytes::Bytes| {
            let count = Arc::clone(&count);
            async move {
                count.fetch_add(1, Ordering::Relaxed);
                (
                    StatusCode::NOT_IMPLEMENTED,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    r#"{"backend":"proxy"}"#,
                )
            }
        });
        let browser = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW as f64)));
        let auth = Arc::new(AuthState::new(
            "rule-fixture-secret".into(),
            Some(Arc::new(FixtureKey)),
            Default::default(),
        )?);
        let state = FrontDoorState::new(backend_addr, BackendState::Down, auth)
            .with_credential_home(home.path().to_owned())
            .with_agent_authority(Arc::new(EveryAgentLive))
            .with_browser_testing(
                BrowserTestingOwner::Native,
                browser.clone(),
                Arc::new(LiveFixture),
            );
        let family = FAMILIES
            .iter()
            .copied()
            .find(|family| family.name() == "rules")
            .context("registered RulesFamily")?;
        let mut active_values = serde_json::Map::from_iter([(
            "workflow.definition_regex_max_length".into(),
            Value::from(2048),
        )]);
        if let Some(timeout) = external_inventory {
            active_values.insert(
                "mcp_client_proxy.refresh_timeout".into(),
                Value::from(timeout.as_secs_f64()),
            );
        }
        let (config_publisher, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(active_values),
        });
        let frames = Arc::new(PublishedFrames::default());
        let mut services = Extensions::new();
        let inventory_owner = if external_inventory.is_some() {
            let owner = crate::ag4_checkouts_fence::arm(&run, &pool).await?;
            let backend = configure_external(ExternalBackend::new(
                Arc::clone(&pool),
                &export_home,
                Default::default(),
                Arc::new(InventoryPolicy),
            ));
            backend.bind_config(config.clone());
            services.insert(backend);
            Some(owner)
        } else {
            None
        };
        let mut deps = ServeDeps {
            composer_release: None,
            pool: pool.clone(),
            services: &mut services,
            #[cfg(unix)]
            worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                tokio::sync::watch::channel(None).1,
            ),
        };
        let registry = if let Some(inventory) = inventory {
            ToolRegistry::new(vec![contribute_with_agent_inventory(
                pool.clone(),
                deps.services,
                Some(inventory),
            )])?
        } else {
            production_registry(&mut deps)?
        };
        let context = Arc::new(FamilyContext::new(ContextParts {
            publisher: frames.clone(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool.clone()),
            config,
            home: export_home,
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions: services,
        }));
        gobby_workflows::registry::bind_export_home(&context);
        family
            .start(&context)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        let state = FrontDoorState { context, ..state };
        let routes = BTreeMap::from([("rules".into(), RouteBackend::Native)]);
        let door = FrontDoor::new(state.clone(), RouteTable::new(FAMILIES, &routes, &state));
        let backend = tokio::spawn(async move {
            axum::serve(listener, fallback)
                .await
                .expect("serve loopback fallback");
        });
        Ok(Self {
            pool,
            registry,
            door,
            browser,
            peer: "127.0.0.1:4000".parse()?,
            backend_attempts,
            frames,
            backend,
            _inventory_owner: inventory_owner,
            _home: home,
            _run: run,
        })
    }

    pub fn relays(&self) -> usize {
        self.backend_attempts.load(Ordering::Relaxed)
    }

    pub fn database_url(&self) -> &str {
        self._run.url()
    }

    pub fn home(&self) -> &std::path::Path {
        self._home.path()
    }

    pub fn frames(&self) -> Vec<Value> {
        self.frames.0.lock().expect("frame capture").clone()
    }

    pub async fn watch_revisions(&self) -> Result<RevisionWatch> {
        let (client, mut connection) = tokio_postgres::connect(self._run.url(), NoTls).await?;
        let (tx, pending) = mpsc::unbounded_channel();
        let connection = tokio::spawn(async move {
            while let Some(Ok(message)) = poll_fn(|cx| connection.poll_message(cx)).await {
                if let AsyncMessage::Notification(message) = message
                    && tx.send(message.payload().to_owned()).is_err()
                {
                    break;
                }
            }
        });
        let watch = RevisionWatch {
            client,
            pending,
            connection,
        };
        watch
            .client
            .batch_execute("LISTEN gobby_definition_revisions")
            .await?;
        Ok(watch)
    }

    pub async fn install_failure_fixture(&self, sql: &str) -> Result<()> {
        let mut client = self.pool.get().await?;
        let transaction = client.transaction().await?;
        // The pool uses the restricted runtime role. Only this fixture DDL uses the login role.
        transaction.batch_execute("SET LOCAL ROLE NONE").await?;
        transaction.batch_execute(sql).await?;
        transaction.commit().await?;
        Ok(())
    }

    pub fn confined_cookie(&self, project: &str) -> String {
        let claims = AgentClaims {
            kind: "agent_run".into(),
            session_id: "2a400000-0000-4000-8000-000000000003".into(),
            project_id: project.into(),
            machine_id: MACHINE.into(),
            agent_run_id: Some("2a400000-0000-4000-8000-000000000004".into()),
            managed_execution_id: None,
            iat: NOW,
            exp: NOW + 3600,
        };
        format!("gobby_session={}", self.browser.mint(USER, &claims))
    }

    pub async fn send(
        &self,
        method: Method,
        uri: &str,
        body: &Value,
        cookie: Option<&str>,
    ) -> Result<Reply> {
        match cookie {
            Some(cookie) => {
                self.send_with_header(method, uri, body, "cookie", cookie)
                    .await
            }
            None => {
                let authorization =
                    format!("Bearer {}", gobby_core::api_key_format::encode(&[7; 32]));
                self.send_with_header(method, uri, body, "authorization", &authorization)
                    .await
            }
        }
    }

    pub async fn send_agent(&self, method: Method, uri: &str, body: &Value) -> Result<Reply> {
        let authorization = agent_bearer(&SIGNING_KEY);
        self.send_with_header(method, uri, body, "authorization", &authorization)
            .await
    }

    async fn send_with_header(
        &self,
        method: Method,
        uri: &str,
        body: &Value,
        header: &str,
        value: &str,
    ) -> Result<Reply> {
        let payload = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        self.send_body(method, uri, payload, header, value).await
    }

    pub async fn observe_request_body(
        &self,
        uri: &str,
        body: &Value,
        cookie: Option<&str>,
    ) -> Result<(Reply, bool)> {
        let (read, mut observed) = tokio::sync::oneshot::channel();
        let bytes = bytes::Bytes::from(body.to_string());
        let payload = Body::from_stream(futures_util::stream::once(async move {
            let _ = read.send(());
            Ok::<_, std::io::Error>(bytes)
        }));
        let authorization = format!("Bearer {}", gobby_core::api_key_format::encode(&[7; 32]));
        let (header, value) = cookie.map_or(("authorization", authorization.as_str()), |cookie| {
            ("cookie", cookie)
        });
        let reply = self
            .send_body(Method::POST, uri, payload, header, value)
            .await?;
        Ok((reply, observed.try_recv().is_ok()))
    }

    async fn send_body(
        &self,
        method: Method,
        uri: &str,
        payload: Body,
        header: &str,
        value: &str,
    ) -> Result<Reply> {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "127.0.0.1:60887")
            .header("content-type", "application/json")
            .header(header, value);
        let request = request.body(payload)?;
        let response = self.door.handle(request, self.peer, false).await;
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        let body = serde_json::from_slice(&bytes)
            .with_context(|| format!("{uri}: JSON response ({status})"))?;
        Ok(Reply {
            status,
            body,
            raw: bytes.to_vec(),
        })
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.backend.abort();
    }
}
