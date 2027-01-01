//! `gdaemon serve` tests: bootstrap loading, bind addresses, the accept loop and the fd limit.

#[cfg(unix)]
use super::doors::AcceptSource;
use super::doors::accept;
use super::*;
#[cfg(unix)]
use gobby_core::family::Extensions;
use std::time::Duration;
use tokio::net::TcpStream;

#[cfg(unix)]
mod native_tool_ai;
#[cfg(unix)]
mod stop_confirmation;
#[cfg(unix)]
mod summary_cli;

mod serving_owner {
    mod production;
    mod switch_routes;

    use std::{sync::Arc, time::Duration};

    use gobby_core::{
        config::EmbeddingConfig,
        embedding_generation::{
            EmbeddingGenerationError as Error, EmbeddingGenerationState, EmbeddingServingBinding,
            ProjectionSourceKind::Memory, ServingGeneration,
        },
        postgres::connect_readwrite_without_grant,
        postgres_pool::{Pool, PoolSettings},
        route_family::BoxFut,
        schema::{SchemaRunner, schema_identity},
        write_fence::WriteFence,
    };
    use gobby_test_support::{
        database::start_migrated_run_database,
        hub_guard::{check_test_hub, database_url_for_tests},
    };
    use uuid::Uuid;

    use crate::{
        family_start::FAMILY_STOP_BUDGET,
        lifecycle::worker_handshake::RunnerMode,
        periodic::{self, AdmissionDeps, Registry},
        serve::embedding_generation::{
            ServingConsumer, ServingOwner, ServingRegistration, ServingSource, bind, group,
        },
    };

    struct NativeConsumer;

    impl ServingSource for NativeConsumer {
        fn capture(&self) -> BoxFut<'_, Result<EmbeddingServingBinding, Error>> {
            Box::pin(async {
                Ok(EmbeddingServingBinding {
                    config: EmbeddingConfig {
                        api_base: "http://127.0.0.1:1/v1".into(),
                        model: "serving-owner-fixture".into(),
                        api_key: None,
                        query_prefix: None,
                        timeout_seconds: FAMILY_STOP_BUDGET.as_secs(),
                    },
                    dim: 3,
                    physical_names: Some([(Memory, "memories@owner-fixture".into())].into()),
                    generation: "owner-fixture".into(),
                    revision: 1,
                    caught_up_watermark: 0,
                })
            })
        }

        fn rebuild<'a>(
            &'a self,
            _binding: &'a EmbeddingServingBinding,
        ) -> BoxFut<'a, Result<(), Error>> {
            Box::pin(async { Ok(()) })
        }
    }

    pub(super) fn with_hub(test: impl AsyncFnOnce(Arc<Pool>, Uuid)) {
        with_hub_pool_size(2, test);
    }

    fn with_hub_pool_size(max_size: usize, test: impl AsyncFnOnce(Arc<Pool>, Uuid)) {
        let url = database_url_for_tests().unwrap_or_else(|error| panic!("{error}"));
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("DATABASE_URL names the isolated test hub");
        let identity = schema_identity();
        let run = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut client = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut client, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("start a migrated run database");
        let pool = Arc::new(
            Pool::build(
                run.url(),
                PoolSettings {
                    max_size,
                    application_name: "gobby-gdaemon-test-embedding-serving-owner".into(),
                    acquire_timeout: FAMILY_STOP_BUDGET,
                },
            )
            .unwrap(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(test(pool, Uuid::new_v4()));
    }

    const DEPLOYMENT: &str = "daemon-serving-fixture";

    async fn arm_fence(pool: &Pool, epoch: i64) -> WriteFence {
        pool.get()
            .await
            .unwrap()
            .execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ($1, $2, 'fixture') ON CONFLICT (deployment_token) DO UPDATE
                 SET fencing_epoch = EXCLUDED.fencing_epoch",
                &[&DEPLOYMENT, &epoch],
            )
            .await
            .unwrap();
        let fence = WriteFence::new(DEPLOYMENT, epoch);
        pool.rebind_fence(fence.clone());
        fence
    }

    async fn owner(pool: &Arc<Pool>, id: Uuid) -> Arc<ServingOwner> {
        let fence = arm_fence(pool, 1).await;
        let owner = Arc::new(ServingOwner::new(
            EmbeddingGenerationState::new(Arc::clone(pool)),
            id,
            FAMILY_STOP_BUDGET,
            Arc::new(NativeConsumer),
            pool.capture_fence_for(&fence).unwrap(),
        ));
        owner.attach(&Arc::new(
            gobby_core::embedding_generation::EmbeddingServingSlot::shared(),
        ));
        owner
    }

    fn registry() -> Arc<Registry> {
        Arc::new(Registry::new(vec![group(FAMILY_STOP_BUDGET / 3)]))
    }

    async fn await_serving(
        current: impl Fn() -> Option<Arc<ServingGeneration>>,
    ) -> Option<Arc<ServingGeneration>> {
        tokio::time::timeout(FAMILY_STOP_BUDGET, async {
            loop {
                if let Some(serving) = current() {
                    break serving;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .ok()
    }

    async fn acknowledged_at(pool: &Pool, id: Uuid) -> Option<f64> {
        pool.transaction::<_, Error, _>(None, async |transaction| {
            Ok(transaction
                .query_opt(
                    "SELECT EXTRACT(EPOCH FROM updated_at)::float8
                     FROM embedding_generation_acks
                     WHERE daemon_instance_id = $1 AND acknowledged IS TRUE",
                    &[&id],
                )
                .await?
                .map(|row| row.get(0)))
        })
        .await
        .unwrap()
    }

    #[test]
    fn daemon_serving_owner_starts_once_and_stops_with_generation() {
        with_hub(async |pool, id| {
            let owner = owner(&pool, id).await;
            let registry = registry();
            bind(&registry, Some(Arc::clone(&owner))).unwrap();
            assert_eq!(registry.bound_natives().len(), 1);
            assert!(bind(&registry, Some(Arc::clone(&owner))).is_err());

            let driver = periodic::start(RunnerMode::Rust, registry, AdmissionDeps { hub: true })
                .expect("start the R4 driver");
            let serving = await_serving(|| owner.current())
                .await
                .expect("lease activated");
            let acknowledged = acknowledged_at(&pool, id).await.expect("initial ack");
            let renewal = tokio::time::timeout(FAMILY_STOP_BUDGET, async {
                let mut poll = tokio::time::interval(Duration::from_millis(100));
                loop {
                    poll.tick().await;
                    let renewed = acknowledged_at(&pool, id).await.expect("live ack");
                    if renewed > acknowledged {
                        break renewed;
                    }
                }
            })
            .await;
            let same_lease = owner
                .current()
                .is_some_and(|current| Arc::ptr_eq(&serving, &current));
            driver.lease_lost().await;

            renewal.expect("the single owner renewed its acknowledgement");
            assert!(same_lease, "renewal kept the original serving generation");
            assert!(serving.lease.assert_serving().is_err());
            assert!(owner.current().is_none());
            let stopped = acknowledged_at(&pool, id).await;
            assert!(matches!(owner.retarget().await, Err(Error::StaleRetarget)));
            assert_eq!(acknowledged_at(&pool, id).await, stopped);
        });
    }

    #[test]
    fn native_serving_owner_can_run_without_switch_seams() {
        with_hub(async |pool, id| {
            let default_registry = registry();
            bind(&default_registry, None).unwrap();
            assert!(default_registry.bound_natives().is_empty());
            let dormant = periodic::start(
                RunnerMode::Rust,
                default_registry,
                AdmissionDeps { hub: true },
            )
            .expect("start R4 with the dormant default");
            dormant.lease_lost().await;
            assert!(acknowledged_at(&pool, id).await.is_none());

            let owner = owner(&pool, id).await;
            let enabled_registry = registry();
            bind(&enabled_registry, Some(Arc::clone(&owner))).unwrap();
            let active = periodic::start(
                RunnerMode::Rust,
                enabled_registry,
                AdmissionDeps { hub: true },
            )
            .expect("start R4 with just the consumer");
            let serving = await_serving(|| owner.current()).await;
            active.lease_lost().await;
            let serving = serving.expect("native consumer acquires a lease without switch seams");
            assert_eq!(serving.binding.config.model, "serving-owner-fixture");
            assert_eq!(
                serving.binding.collection(Memory, "memories").unwrap(),
                "memories@owner-fixture"
            );
            assert!(acknowledged_at(&pool, id).await.is_some());
        });
    }

    #[test]
    fn successive_daemon_serving_leases_share_one_acknowledgement() {
        with_hub(async |pool, id| {
            let consumer = Arc::new(ServingConsumer::new(Arc::new(NativeConsumer)));
            let slot = consumer.slot();
            let registration =
                ServingRegistration::new(Arc::clone(&pool), Arc::clone(&consumer), id);
            for epoch in [1_i64, 2] {
                let fence = arm_fence(&pool, epoch).await;
                let registry = Arc::new(Registry::new(vec![ServingRegistration::group()]));
                registration
                    .bind(&registry, &WriteFence::new(DEPLOYMENT, epoch + 1))
                    .unwrap();
                assert!(registry.bound_natives().is_empty());
                registration.bind(&registry, &fence).unwrap();
                let driver =
                    periodic::start(RunnerMode::Rust, registry, AdmissionDeps { hub: true })
                        .expect("start the R4 driver");
                let active = await_serving(|| consumer.current()).await;
                let observed = slot.current();
                driver.lease_lost().await;
                assert!(Arc::ptr_eq(
                    &active.expect("the daemon lease activated"),
                    &observed.expect("the shared slot published the lease"),
                ));
                assert!(slot.current().is_none(), "lease loss retires the owner");
            }

            let acknowledgements: i64 = pool
                .transaction::<_, Error, _>(None, async |transaction| {
                    Ok(transaction
                        .query_one("SELECT COUNT(*) FROM embedding_generation_acks", &[])
                        .await?
                        .get(0))
                })
                .await
                .unwrap();
            assert_eq!(
                acknowledgements, 1,
                "the next lease reused the daemon's ack"
            );
            assert!(acknowledged_at(&pool, id).await.is_some());
        });
    }
}

#[test]
fn disabled_front_door_refuses_with_typed_message() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("bootstrap.yaml");
    gobby_core::durable_file::durable_replace(&path, b"front_door:\n  enabled: false\n", 0o600)
        .expect("write bootstrap");

    let error = load_enabled_bootstrap(&path).expect_err("disabled front door must refuse");

    assert!(
        error.to_string().starts_with("front_door_disabled:"),
        "{error}"
    );
}

#[test]
fn native_memory_refuses_a_start_without_native_hooks() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("bootstrap.yaml");
    for (routes, refused) in [
        ("{}", false),
        ("{hooks: proxy}", true),
        ("{hooks: compare}", true),
        ("{hooks: proxy, memory: native}", true),
        ("{hooks: proxy, memory: proxy}", false),
        ("{hooks: compare, memory: proxy}", false),
    ] {
        let bootstrap = format!("front_door:\n  routes: {routes}\n");
        gobby_core::durable_file::durable_replace(&path, bootstrap.as_bytes(), 0o600)
            .expect("write bootstrap");
        for (door, answer) in [
            ("start", load_enabled_bootstrap(&path).map(drop)),
            ("proof", check_start_routes(&path)),
        ] {
            assert_eq!(answer.is_err(), refused, "{door} with {routes}: {answer:?}");
            if let Err(error) = answer {
                let error = error.to_string();
                assert!(
                    error.starts_with("memory_requires_native_hooks:")
                        && error.contains("set front_door.routes.memory to proxy"),
                    "{error}"
                );
            }
        }
    }
}

#[tokio::test]
async fn bind_host_family_matches_the_python_backend() -> Result<()> {
    let localhost = bind_addr("localhost", 60887).await?;
    let ipv6 = bind_addr("::1", 60887).await?;

    assert_eq!(localhost, SocketAddr::from(([127, 0, 0, 1], 60887)));
    assert!(ipv6.is_ipv6());
    Ok(())
}

/// Bind `host` on a free port in each way a start does: the hub start's HTTP and WebSocket
/// listeners through [`bind`], and both of the node start's through [`bind_listeners`].
async fn bind_each_way(host: &str, tls_mode: TlsMode) -> [(&'static str, Result<()>); 3] {
    let http = bind(host, 0, tls_mode, 1, false).await.map(drop);
    let ws = bind(host, 0, tls_mode, 1, true).await.map(drop);
    let node = bind_listeners(host, 0, tls_mode).await.map(drop);
    [("hub HTTP", http), ("hub WebSocket", ws), ("node", node)]
}

/// With TLS off, the address that would be bound decides, not the text of the host: a
/// `bind_host` such as `localhost` is accepted by name, and a resolver can answer it with any
/// address. `0x0` stands in for such a name. It is the old numeric spelling of `0.0.0.0`,
/// which the system resolver reads without DNS or the hosts file.
///
/// The refusal names the host and the address. It comes before the bind, so no operating
/// system error is in it, also for `192.0.2.1`, a documentation address.
///
/// Python has no such check: it passes `bind_host` on to the bind
/// (`src/gobby/runner_lifecycle.py:236-239`, `src/gobby/servers/websocket/server.py:721-724`).
#[tokio::test]
async fn plaintext_bind_refuses_an_address_that_is_not_loopback() {
    let mut wrong = Vec::new();
    for (host, address) in [
        ("0x0", "0.0.0.0"),
        ("0.0.0.0", "0.0.0.0"),
        ("::", "::"),
        ("::ffff:0.0.0.0", "::ffff:0.0.0.0"),
        ("192.0.2.1", "192.0.2.1"),
    ] {
        for (way, bound) in bind_each_way(host, TlsMode::Off).await {
            let Err(error) = bound else {
                wrong.push(format!("{way}: {host} was bound"));
                continue;
            };
            let message = format!("{error:#}");
            let bind_tried = error.chain().any(|cause| cause.is::<std::io::Error>());
            if bind_tried || !message.contains(host) || !message.contains(address) {
                wrong.push(format!("{way}: {host} failed with: {message}"));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "not refused before the bind with host and address: {wrong:#?}"
    );
}

/// What a plaintext front door goes on binding, and that TLS lifts the restriction. Passes
/// without the refusal. It fails if the refusal forgets IPv4-mapped loopback or ignores the
/// TLS mode.
#[tokio::test]
async fn loopback_binds_in_plaintext_and_any_address_with_tls() {
    for (host, tls_mode) in [
        ("127.0.0.1", TlsMode::Off),
        ("::1", TlsMode::Off),
        ("::ffff:127.0.0.1", TlsMode::Off),
        ("0.0.0.0", TlsMode::SelfSigned),
        ("0.0.0.0", TlsMode::Files),
    ] {
        // `::ffff:127.0.0.1` also gets a companion listener on `::1`.
        if host.contains(':')
            && (TcpListener::bind((host, 0)).await.is_err()
                || TcpListener::bind(("::1", 0)).await.is_err())
        {
            println!("{host} or its companion is unavailable here; skipping it");
            continue;
        }
        for (way, bound) in bind_each_way(host, tls_mode).await {
            assert!(bound.is_ok(), "{way}: {host} with {tls_mode:?}: {bound:?}");
        }
    }
}

#[test]
fn missing_bootstrap_serves_default_ports() {
    let dir = tempfile::tempdir().expect("tempdir");

    let bootstrap = load_enabled_bootstrap(&dir.path().join("bootstrap.yaml")).expect("defaults");

    assert_eq!(
        (bootstrap.daemon_port, bootstrap.websocket_port),
        (DEFAULT_DAEMON_PORT, DEFAULT_WEBSOCKET_PORT)
    );
    assert!(bootstrap.front_door.enabled);
}

/// A listener whose first `emfiles` accepts fail with EMFILE.
#[cfg(unix)]
struct ExhaustedListener {
    listener: TcpListener,
    emfiles: std::sync::Mutex<usize>,
}

#[cfg(unix)]
impl AcceptSource for ExhaustedListener {
    fn accept(&self) -> impl Future<Output = std::io::Result<(TcpStream, SocketAddr)>> + Send {
        let exhausted = {
            let mut left = self.emfiles.lock().expect("fixture exhaustion counter");
            let exhausted = *left > 0;
            *left = left.saturating_sub(1);
            exhausted
        };
        async move {
            if exhausted {
                return Err(std::io::Error::from_raw_os_error(libc::EMFILE));
            }
            self.listener.accept().await
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn accept_loop_serves_after_transient_emfile() -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let auth = Arc::new(AuthState::new(
        "test-secret".into(),
        None,
        Default::default(),
    )?);
    let state = FrontDoorState::new("127.0.0.1:1".parse()?, BackendState::Down, auth);
    let table = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    let exhausted = ExhaustedListener {
        listener,
        emfiles: 2.into(),
    };
    let mut accept_loop = tokio::spawn(accept(exhausted, FrontDoor::new(state, table), None));

    let round_trip = async {
        let mut client = TcpStream::connect(addr).await?;
        client
            .write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut response = String::new();
        client.read_to_string(&mut response).await?;
        anyhow::Ok(response)
    };
    let response = tokio::select! {
        biased;
        finished = &mut accept_loop => panic!("accept loop exited on EMFILE: {finished:?}"),
        response = tokio::time::timeout(Duration::from_secs(10), round_trip) => response??,
    };

    assert!(response.starts_with("HTTP/1.1 "), "{response}");
    accept_loop.abort();
    Ok(())
}

/// A liveness check that reports every capability live.
struct AlwaysLive;

impl crate::front_door::admission::browser::CapabilityLiveness for AlwaysLive {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a gobby_core::admission::AgentClaims,
    ) -> gobby_core::route_family::BoxFut<
        'a,
        Result<bool, crate::front_door::admission::agent::AuthorityUnavailable>,
    > {
        Box::pin(async { Ok(true) })
    }
}

/// The no-worker form has no Python to mint or verify class B cookies, so the native
/// registry decides them there; the worker form keeps Python's ownership.
#[test]
fn class_b_owner_follows_the_start_form() {
    use crate::front_door::admission::browser::BrowserTesting;

    let native = |form| {
        matches!(
            browser_testing_for(form, Arc::new(AlwaysLive)),
            BrowserTesting::Native { .. }
        )
    };
    assert!(!native(StartForm::Worker), "the worker form keeps Python");
    assert!(native(StartForm::NoWorker), "the no-worker form is native");
}

/// Without a usable Host header, a native class B decision reads the host from the
/// accepted connection's local address, as Starlette reads the ASGI `server` address. A
/// loopback connection is admitted, while a remote Host on the same connection is refused.
#[tokio::test]
async fn class_b_host_falls_back_to_the_connection_local_address() -> Result<()> {
    use crate::front_door::admission::browser::{BrowserTestingOwner, BrowserTestingRegistry};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let auth = Arc::new(AuthState::new(
        "test-secret".into(),
        None,
        Default::default(),
    )?);
    let registry = Arc::new(BrowserTestingRegistry::new());
    let claims = gobby_core::admission::AgentClaims {
        kind: "agent_run".into(),
        session_id: "sess-1".into(),
        project_id: "proj-a".into(),
        machine_id: "machine-1".into(),
        agent_run_id: Some("run-1".into()),
        managed_execution_id: None,
        iat: 0,
        exp: 0,
    };
    let cookie = format!("gobby_session={}", registry.mint("user-1", &claims));
    let state = FrontDoorState::new("127.0.0.1:1".parse()?, BackendState::Down, auth)
        .with_browser_testing(BrowserTestingOwner::Native, registry, Arc::new(AlwaysLive));
    let routes = BTreeMap::from([("health".to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(FAMILIES, &routes, &state);
    let accept_loop = tokio::spawn(accept(listener, FrontDoor::new(state, table), None));

    let status_line = |host: &'static str| {
        let request = format!("GET /api/health HTTP/1.0\r\n{host}Cookie: {cookie}\r\n\r\n");
        async move {
            let mut client = TcpStream::connect(addr).await?;
            client.write_all(request.as_bytes()).await?;
            let mut response = String::new();
            client.read_to_string(&mut response).await?;
            anyhow::Ok(response.lines().next().unwrap_or_default().to_owned())
        }
    };
    let lines = tokio::time::timeout(Duration::from_secs(10), async {
        anyhow::Ok([
            status_line("").await?,
            status_line("Host: gobby.example\r\n").await?,
        ])
    })
    .await??;
    accept_loop.abort();

    // Admitted, the native health route answers the unreachable backend's typed 503.
    assert_eq!(
        lines,
        ["HTTP/1.0 503 Service Unavailable", "HTTP/1.0 403 Forbidden"]
    );
    Ok(())
}

/// A configuration epoch whose `cors_origins` lists only `origin`.
fn cors_epoch(revision: i64, origin: &str) -> gobby_core::family::ConfigEpoch {
    let serde_json::Value::Object(values) = serde_json::json!({ "cors_origins": [origin] }) else {
        unreachable!("the literal is an object");
    };
    gobby_core::family::ConfigEpoch {
        revision,
        active_values: Arc::new(values),
    }
}

/// The `Access-Control-Allow-Origin` a served door answers a refused request from `origin`
/// with, if any. The request's Authorization is a bare word that names no bearer, which
/// the front door refuses itself.
async fn echoed_origin(addr: SocketAddr, origin: &str) -> Result<Option<String>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let request = format!(
        "GET /api/tasks HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: {origin}\r\n\
         Authorization: Token\r\nConnection: close\r\n\r\n"
    );
    let mut client = TcpStream::connect(addr).await?;
    client.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    client.read_to_string(&mut response).await?;
    anyhow::ensure!(
        response.starts_with("HTTP/1.1 401 "),
        "the bare Authorization word is refused: {response}"
    );
    Ok(response.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("access-control-allow-origin")
            .then(|| value.trim().to_owned())
    }))
}

/// The CORS policy is restart-bound: each door reads it once, from the configuration epoch
/// current when the door starts, and a later epoch changes nothing. A start whose families
/// failed passes no family context, and its doors keep Python's default origins.
#[tokio::test]
async fn doors_read_cors_origins_from_the_start_epoch_and_default_without_a_context() -> Result<()>
{
    const CONFIGURED: &str = "https://app.example.test";
    const LOCALHOST: &str = "http://localhost:5173";

    let context = Arc::new(FamilyContext::unconfigured());
    context
        .config_publisher()
        .reload(|| async { anyhow::Ok(cors_epoch(1, CONFIGURED)) })
        .await?;
    let mut observed = Vec::new();
    for (revision, label, door_context) in [
        (2, "start epoch", Some(Arc::clone(&context))),
        (3, "no context", None),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let auth = Arc::new(AuthState::new(
            "test-secret".into(),
            None,
            Default::default(),
        )?);
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let listeners = vec![PublicListener {
                listener,
                backend: "127.0.0.1:1".parse()?,
                ws_listener: false,
            }];
            let shared = ListenerShared {
                context: door_context,
                ..ListenerShared::default()
            };
            let shutdown = async {
                let _ = stopped.await;
            };
            serve_with_runtime(listeners, &BTreeMap::new(), None, auth, shared, shutdown).await
        });
        let rows = tokio::time::timeout(Duration::from_secs(10), async {
            let at_start = [
                echoed_origin(addr, CONFIGURED).await?,
                echoed_origin(addr, LOCALHOST).await?,
            ];
            // A later epoch that lists only localhost, published after the door started.
            let published = context
                .config_publisher()
                .reload(|| async { anyhow::Ok(cors_epoch(revision, LOCALHOST)) })
                .await?;
            anyhow::ensure!(published, "the later epoch is published");
            let after_publish = [
                echoed_origin(addr, CONFIGURED).await?,
                echoed_origin(addr, LOCALHOST).await?,
            ];
            anyhow::Ok((at_start, after_publish))
        })
        .await??;
        let _ = stop.send(());
        server.await??;
        observed.push((label, rows));
    }
    let configured = [Some(CONFIGURED.to_owned()), None];
    let default = [None, Some(LOCALHOST.to_owned())];
    assert_eq!(
        observed,
        [
            ("start epoch", (configured.clone(), configured)),
            ("no context", (default.clone(), default)),
        ]
    );
    Ok(())
}

/// Set only in the child process of a routed activation test, to the parent's temporary
/// directory: its `logs` subdirectory for the unreadable-start test, and the directory
/// itself (also the child's Gobby home) for the tests that use [`run_child`].
#[cfg(unix)]
const ROUTED_START_CHILD: &str = "GOBBY_SERVE_TEST_ROUTED_START_CHILD";

/// The record a child emits once routed logging is active.
#[cfg(unix)]
const AFTER_ACTIVATION: &str = "fixture record after routed activation";

/// The start's unreadable-configuration warning.
#[cfg(unix)]
const UNREADABLE_AT_START: &str = "the active configuration is unreadable at start";

/// The degraded fixture family's start warning.
#[cfg(unix)]
const STARTED_DEGRADED: &str = "family fixture_starts_degraded started degraded";

/// An epoch source whose reads fail until it is made readable, and then answer its stored
/// epoch.
#[cfg(unix)]
struct UnreadableUntilSet {
    readable: std::sync::atomic::AtomicBool,
    stored: gobby_core::family::ConfigEpoch,
}

#[cfg(unix)]
impl UnreadableUntilSet {
    /// A source storing `values` at revision 1, readable from the start when `readable`.
    fn storing(values: serde_json::Value, readable: bool) -> Self {
        let serde_json::Value::Object(active_values) = values else {
            panic!("active values are an object");
        };
        Self {
            readable: std::sync::atomic::AtomicBool::new(readable),
            stored: gobby_core::family::ConfigEpoch {
                revision: 1,
                active_values: Arc::new(active_values),
            },
        }
    }
}

#[cfg(unix)]
impl Default for UnreadableUntilSet {
    /// Unreadable, then storing no row.
    fn default() -> Self {
        Self {
            readable: std::sync::atomic::AtomicBool::new(false),
            stored: gobby_core::family::ConfigEpoch::unpublished(),
        }
    }
}

#[cfg(unix)]
impl crate::family_start::ConfigEpochSource for UnreadableUntilSet {
    fn read(
        &self,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = anyhow::Result<gobby_core::family::ConfigEpoch>> + Send + '_>,
    > {
        let readable = self.readable.load(std::sync::atomic::Ordering::SeqCst);
        let stored = self.stored.clone();
        Box::pin(async move {
            anyhow::ensure!(readable, "the fixture's configuration store is unreachable");
            Ok(stored)
        })
    }
}

/// A frame publisher with no subscribers.
#[cfg(unix)]
struct NoFrames;

#[cfg(unix)]
impl gobby_core::family::FramePublisher for NoFrames {
    fn publish_frames(
        &self,
        _filter: &serde_json::Value,
        _frames: Vec<String>,
    ) -> Result<(), gobby_core::family::PublishRefused> {
        Err(gobby_core::family::PublishRefused)
    }
}

/// A family whose start fails without stopping the phase, so it runs degraded.
#[cfg(unix)]
struct StartsDegraded;

#[cfg(unix)]
impl RouteFamily<FrontDoorState> for StartsDegraded {
    fn name(&self) -> &'static str {
        "fixture_starts_degraded"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> axum::Router<FrontDoorState> {
        axum::Router::new()
    }

    fn start<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
    ) -> gobby_core::route_family::BoxFut<'a, Result<(), gobby_core::family::lifecycle::HookError>>
    {
        Box::pin(async {
            Err(gobby_core::family::lifecycle::HookError::Ordinary {
                message: "the fixture's store is unavailable".into(),
            })
        })
    }
}

/// The files under `dir`, or none when it does not exist.
#[cfg(unix)]
fn files_in(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
    files.sort();
    files
}

/// Lets paused time run forward by `span`, so every timer inside it fires.
#[cfg(unix)]
async fn let_time_pass(span: Duration) {
    let _ = tokio::time::timeout(span, std::future::pending::<()>()).await;
}

/// Child: a start whose epoch read fails and whose one family starts degraded, through the
/// serve path's routed activation and configuration poller, under paused time.
#[cfg(unix)]
async fn start_with_an_unreadable_configuration(logs: std::path::PathBuf) {
    const EVERY: Duration = Duration::from_secs(1);
    crate::logging::install_pre_config();
    let source = Arc::new(UnreadableUntilSet::default());
    let degraded: &'static StartsDegraded = Box::leak(Box::new(StartsDegraded));
    let families: Vec<&'static dyn RouteFamily<FrontDoorState>> = vec![degraded];
    let started = crate::family_start::prepare(crate::family_start::PrepareInputs {
        serve_pool: None,
        home: std::path::PathBuf::from("/nonexistent/gobby-home"),
        routes: BTreeMap::from([(degraded.name().to_owned(), RouteBackend::Native)]),
        publisher: Arc::new(NoFrames),
        backend: None,
        lease: None,
        epoch_source: source.clone(),
        cpu_count: 8,
        families,
        extensions: Extensions::new(),
        startup: None,
    })
    .await
    .expect("a degraded family and an unreadable configuration do not fail the start");
    assert!(!started.config_read, "the start's epoch read failed");

    let routed = RoutedActivation {
        settings: crate::logging::LogSettings::defaults(logs.clone()),
        backend_command: Some("fixture-backend".to_owned()),
        start_warnings: started.start_warnings.clone(),
        diagnostics: Default::default(),
        config: started.ctx.subscribe_config(),
    };
    let (applier, first_read) = routed
        .start(started.config_read)
        .await
        .expect("a start that waits for its first read returns at once");
    let poller = crate::family_start::spawn_config_poller(
        source.clone(),
        started.ctx.config_publisher(),
        EVERY,
        first_read,
    );

    let_time_pass(EVERY * 5).await;
    let before_read = files_in(&logs);
    source
        .readable
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let_time_pass(EVERY * 2).await;
    let after_read = files_in(&logs);
    poller.abort();
    if let Some(applier) = &applier {
        applier.abort();
    }

    assert_eq!(
        before_read,
        Vec::<std::path::PathBuf>::new(),
        "a routed log file exists before the first successful configuration read"
    );
    for name in ["daemon.log", "errors.log"] {
        assert!(
            after_read.contains(&logs.join(name)),
            "{name} is missing after the first successful read: {after_read:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn an_unreadable_start_writes_no_routed_file_until_a_read_succeeds_then_replays_its_warnings_once()
{
    if let Some(logs) = std::env::var_os(ROUTED_START_CHILD) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("child runtime")
            .block_on(start_with_an_unreadable_configuration(logs.into()));
        return;
    }

    let home = tempfile::tempdir().expect("temporary logs directory");
    let logs = home.path().join("logs");
    let output = std::process::Command::new(std::env::current_exe().expect("test binary path"))
        .args([
            "--exact",
            "serve::tests::an_unreadable_start_writes_no_routed_file_until_a_read_succeeds_then_replays_its_warnings_once",
            "--nocapture",
        ])
        .env(ROUTED_START_CHILD, &logs)
        .output()
        .expect("child test runs");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    let errors = std::fs::read_to_string(logs.join("errors.log")).unwrap_or_default();
    for warning in [UNREADABLE_AT_START, STARTED_DEGRADED] {
        assert_eq!(
            errors.matches(warning).count(),
            1,
            "the start warning {warning:?} is not in errors.log exactly once: {errors:?}"
        );
        assert_eq!(
            stderr.matches(warning).count(),
            1,
            "the start warning {warning:?} did not reach stderr once before activation: \
             {stderr:?}"
        );
    }
}

/// Runs the test `name` of this module again as a child process, with `dir` in
/// [`ROUTED_START_CHILD`] and as its Gobby home, and no logs directory override from the
/// environment. The child keeps this process's working directory.
#[cfg(unix)]
fn run_child(name: &str, dir: &Path) -> std::process::Output {
    std::process::Command::new(std::env::current_exe().expect("test binary path"))
        .args(["--exact", &format!("serve::tests::{name}"), "--nocapture"])
        .env(ROUTED_START_CHILD, dir)
        .env("GOBBY_HOME", dir)
        .env_remove("GOBBY_LOGGING_DIR")
        .output()
        .expect("child test runs")
}

/// Runs `child` on a paused current-thread runtime.
#[cfg(unix)]
fn block_on_paused(child: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("child runtime")
        .block_on(child);
}

/// Child: a start whose stored level is ERROR and whose one family starts degraded. The
/// stored epoch is readable at start, or only once the poller reads it.
#[cfg(unix)]
async fn start_at_an_error_floor(logs: std::path::PathBuf, readable_at_start: bool) {
    const EVERY: Duration = Duration::from_secs(1);
    crate::logging::install_pre_config();
    let source = Arc::new(UnreadableUntilSet::storing(
        serde_json::json!({"logging.level": "error"}),
        readable_at_start,
    ));
    let degraded: &'static StartsDegraded = Box::leak(Box::new(StartsDegraded));
    let started = crate::family_start::prepare(crate::family_start::PrepareInputs {
        serve_pool: None,
        home: std::path::PathBuf::from("/nonexistent/gobby-home"),
        routes: BTreeMap::from([(degraded.name().to_owned(), RouteBackend::Native)]),
        publisher: Arc::new(NoFrames),
        backend: None,
        lease: None,
        epoch_source: source.clone(),
        cpu_count: 8,
        families: vec![degraded],
        extensions: Extensions::new(),
        startup: None,
    })
    .await
    .expect("a degraded family does not fail the start");
    assert_eq!(started.config_read, readable_at_start);

    let routed = RoutedActivation {
        settings: crate::logging::LogSettings::defaults(logs),
        backend_command: Some("fixture-backend".to_owned()),
        start_warnings: started.start_warnings.clone(),
        diagnostics: Default::default(),
        config: started.ctx.subscribe_config(),
    };
    let (applier, first_read) = routed
        .start(started.config_read)
        .await
        .expect("routed logging activates in a writable directory");
    let poller = crate::family_start::spawn_config_poller(
        source.clone(),
        started.ctx.config_publisher(),
        EVERY,
        first_read,
    );
    let_time_pass(EVERY * 3).await;
    source
        .readable
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let_time_pass(EVERY * 3).await;
    poller.abort();
    if let Some(applier) = &applier {
        applier.abort();
    }
}

/// The child's stderr, and how often each of `warnings` appears in `errors.log` under
/// `logs`.
#[cfg(unix)]
fn error_log_counts(
    output: &std::process::Output,
    logs: &Path,
    warnings: &[&'static str],
) -> (String, Vec<(&'static str, usize)>) {
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let errors = std::fs::read_to_string(logs.join("errors.log")).unwrap_or_default();
    let counts = warnings
        .iter()
        .map(|warning| (*warning, errors.matches(warning).count()))
        .collect();
    (stderr, counts)
}

#[cfg(unix)]
#[test]
fn a_start_read_at_an_error_floor_replays_its_warning_into_the_error_log_once() {
    if let Some(dir) = std::env::var_os(ROUTED_START_CHILD) {
        let logs = std::path::PathBuf::from(dir).join("logs");
        block_on_paused(start_at_an_error_floor(logs, true));
        return;
    }

    let home = tempfile::tempdir().expect("temporary directory");
    let output = run_child(
        "a_start_read_at_an_error_floor_replays_its_warning_into_the_error_log_once",
        home.path(),
    );

    let (stderr, counts) =
        error_log_counts(&output, &home.path().join("logs"), &[STARTED_DEGRADED]);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    assert_eq!(
        counts,
        [(STARTED_DEGRADED, 1)],
        "the start warning is not in errors.log exactly once at an ERROR floor"
    );
}

#[cfg(unix)]
#[test]
fn a_late_first_read_at_an_error_floor_replays_the_start_warnings_into_the_error_log_once() {
    if let Some(dir) = std::env::var_os(ROUTED_START_CHILD) {
        let logs = std::path::PathBuf::from(dir).join("logs");
        block_on_paused(start_at_an_error_floor(logs, false));
        return;
    }

    let home = tempfile::tempdir().expect("temporary directory");
    let output = run_child(
        "a_late_first_read_at_an_error_floor_replays_the_start_warnings_into_the_error_log_once",
        home.path(),
    );

    let (stderr, counts) = error_log_counts(
        &output,
        &home.path().join("logs"),
        &[UNREADABLE_AT_START, STARTED_DEGRADED],
    );
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    assert_eq!(
        counts,
        [(UNREADABLE_AT_START, 1), (STARTED_DEGRADED, 1)],
        "the start warnings are not each in errors.log exactly once at an ERROR floor"
    );
}

/// Child: a start whose default logs directory cannot be created and whose stored epoch
/// names a writable one.
#[cfg(unix)]
async fn start_with_an_unusable_default_directory(dir: std::path::PathBuf) {
    crate::logging::install_pre_config();
    let blocked = dir.join("blocked");
    std::fs::write(
        &blocked,
        "a file where the default logs directory's parent belongs",
    )
    .expect("the blocking file is written");
    let configured = dir.join("configured");
    let source = Arc::new(UnreadableUntilSet::storing(
        serde_json::json!({"logging.dir": configured.to_str().expect("a UTF-8 path")}),
        true,
    ));
    let started = crate::family_start::prepare(crate::family_start::PrepareInputs {
        serve_pool: None,
        home: dir.clone(),
        routes: BTreeMap::new(),
        publisher: Arc::new(NoFrames),
        backend: None,
        lease: None,
        epoch_source: source,
        cpu_count: 8,
        families: Vec::new(),
        extensions: Extensions::new(),
        startup: None,
    })
    .await
    .expect("a start with no families starts");
    assert!(started.config_read, "the start's epoch read succeeded");

    let routed = RoutedActivation {
        settings: crate::logging::LogSettings::defaults(blocked.join("logs")),
        backend_command: Some("fixture-backend".to_owned()),
        start_warnings: started.start_warnings.clone(),
        diagnostics: Default::default(),
        config: started.ctx.subscribe_config(),
    };
    match routed.start(started.config_read).await {
        Ok((applier, _)) => {
            tracing::warn!(target: "gobby.daemon", "{AFTER_ACTIVATION}");
            if let Some(applier) = &applier {
                applier.abort();
            }
        }
        Err(error) => {
            crate::logging::raw_stderr(&format!("routed logging did not activate: {error:#}"))
        }
    }
}

#[cfg(unix)]
#[test]
fn routed_logging_starts_in_the_configured_directory_when_the_default_is_unusable() {
    if let Some(dir) = std::env::var_os(ROUTED_START_CHILD) {
        block_on_paused(start_with_an_unusable_default_directory(dir.into()));
        return;
    }

    let home = tempfile::tempdir().expect("temporary directory");
    let output = run_child(
        "routed_logging_starts_in_the_configured_directory_when_the_default_is_unusable",
        home.path(),
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    let errors = std::fs::read_to_string(home.path().join("configured").join("errors.log"))
        .unwrap_or_default();
    assert_eq!(
        errors.matches(AFTER_ACTIVATION).count(),
        1,
        "routed logging did not start in the configured directory: errors.log {errors:?}, \
         stderr {stderr:?}"
    );
}

#[cfg(unix)]
#[test]
fn serve_startup_raises_the_launchd_fd_soft_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable rlimit for getrlimit to fill.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
        0
    );
    assert!(
        limit.rlim_max > 256,
        "hard limit {} leaves no room",
        limit.rlim_max
    );
    limit.rlim_cur = 256;
    // SAFETY: `limit` is initialized and lowers only the soft value, which is
    // always permitted; nextest runs this test in its own process.
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);

    let (before, after) = raise_nofile_limit(NOFILE_TARGET).expect("raise fd limit");

    // SAFETY: as above for getrlimit.
    assert_eq!(
        unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
        0
    );
    assert_eq!(before, 256);
    assert_eq!(after, NOFILE_TARGET.min(limit.rlim_max));
    assert_eq!(limit.rlim_cur, after);
    assert!(
        limit.rlim_cur > 256,
        "soft limit stayed at {}",
        limit.rlim_cur
    );
}

#[cfg(unix)]
#[test]
fn no_worker_form_routes_logging_with_gdaemon_as_rotation_owner() -> Result<()> {
    use crate::logging::writer::{RotationOwner, owner_for};
    let home = tempfile::tempdir()?;

    let worker = routed_backend_command(StartForm::Worker, home.path())?;
    let no_worker = routed_backend_command(StartForm::NoWorker, home.path())?;

    assert_eq!(
        owner_for(worker.as_deref()),
        RotationOwner::Worker,
        "the worker form's handler rotates: {worker:?}"
    );
    assert_eq!(
        owner_for(no_worker.as_deref()),
        RotationOwner::Gdaemon,
        "with no worker, gdaemon rotates the shared files: {no_worker:?}"
    );
    Ok(())
}

/// The accept loops serve as soon as they are spawned, before the shutdown future is first
/// polled, so a SIGTERM sent once `/api/health` answers must already have a handler. Without
/// one the signal's default action kills the process and graceful shutdown never runs.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn shutdown_signal_handles_sigterm_before_it_is_first_polled() {
    let shutdown = shutdown_signal(RunnerMode::Python);

    // SAFETY: signals this test's own process; nextest runs each test in its own process.
    assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);

    tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .expect("a SIGTERM delivered before the first poll must resolve the shutdown future");
}

/// Under the Rust runner SIGHUP takes the ordered stop, so its handler is registered with
/// the others when the shutdown future is created.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn rust_runner_shutdown_signal_handles_sighup_before_it_is_first_polled() {
    let shutdown = shutdown_signal(RunnerMode::Rust);

    // SAFETY: signals this test's own process; nextest runs each test in its own process.
    assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGHUP) }, 0);

    tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .expect("a SIGHUP delivered before the first poll must resolve the Rust runner's shutdown");
}

/// Sends this test's own process SIGTERM.
#[cfg(unix)]
fn raise_sigterm() {
    // SAFETY: signals this test's own process; nextest runs each test in its own process.
    assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
}

/// The signal task commits the stop itself, with no marker, as soon as the signal resolves.
#[cfg(unix)]
#[tokio::test]
async fn signal_task_hands_off_at_once_with_no_marker() {
    use crate::lifecycle::stop::control::{StopControl, StopIntent, StopRequest};
    let (control, mut requests) = StopControl::new();
    let task = signal_stop(shutdown_signal(RunnerMode::Rust), Some(control.clone()));
    let sent = tokio::time::Instant::now();
    raise_sigterm();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the signal resolves the task");
    let resolved = tokio::time::Instant::now();
    let stop = requests
        .try_recv()
        .expect("the signal's stop was handed off before the task resolved");
    assert_eq!(
        stop.request,
        StopRequest {
            intent: StopIntent::Stop,
            drain_terminals: false,
            source: "signal",
            marker: None,
        }
    );
    assert!(
        stop.budget.t0 >= sent && resolved - stop.budget.t0 <= Duration::from_millis(10),
        "the stop's clock started at the signal and its hand-off followed within 10 ms: {:?}",
        resolved - stop.budget.t0
    );
    let committed = *control.exit_intent().borrow();
    assert_eq!(committed.map(|budget| budget.t0), Some(stop.budget.t0));
}

/// A reservation another caller holds drops the signal's stop and stays that caller's; without
/// a stop control, as under the Python runner, the signal commits nothing.
#[cfg(unix)]
#[tokio::test]
async fn signal_task_leaves_a_held_reservation_and_python_mode_alone() {
    use crate::lifecycle::stop::control::StopControl;
    let (control, mut requests) = StopControl::new();
    let held = control
        .begin(tokio::time::Instant::now())
        .expect("the idle control reserves");
    signal_stop(std::future::ready(()), Some(control.clone())).await;
    assert!(
        requests.try_recv().is_none(),
        "the held stop is not committed"
    );
    assert!(control.in_progress(), "the holder keeps its reservation");
    drop(held);
    assert!(!control.in_progress());

    signal_stop(std::future::ready(()), None).await;
    assert!(requests.try_recv().is_none() && !control.in_progress());
}

/// The shutdown order of the owner and the doors.
#[cfg(unix)]
mod shutdown_order;

/// A refused request whose body the front door never read: the connection must survive
/// the body that arrives after the refusal, and every bound on it must hold.
mod refused_body {
    use std::collections::BTreeMap;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use anyhow::{Context, Result, bail};
    use gobby_core::bootstrap::RouteBackend;
    use gobby_ingress::family::HOOKS_FAMILY;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    use super::accept;
    use crate::auth_family::body::AUTH_JSON_BODY_LIMIT;
    use crate::front_door::auth::AuthState;
    use crate::front_door::health::BackendState;
    use crate::front_door::routes::{FAMILIES, RouteTable};
    use crate::front_door::{FrontDoor, FrontDoorState};

    const ROW_BOUND: Duration = Duration::from_secs(10);
    const STEP: Duration = Duration::from_secs(2);
    const CLOSE_OBSERVABLE: Duration = Duration::from_millis(250);
    const ITERATIONS: usize = 20;
    const BODY: &[u8; 64] = br#"{"hook_type":"pre_tool_use","source":"claude","input_data":{}}  "#;

    /// The door with the hooks family served natively, so a request with no credential is
    /// refused by admission with 401 `missing_auth` before any handler reads its body.
    async fn refusing_door(listener: TcpListener) -> Result<JoinHandle<Result<()>>> {
        let auth = Arc::new(AuthState::new(
            "test-secret".into(),
            None,
            Default::default(),
        )?);
        let state = FrontDoorState::new("127.0.0.1:1".parse()?, BackendState::Down, auth);
        let routes = BTreeMap::from([(HOOKS_FAMILY.to_owned(), RouteBackend::Native)]);
        let table = RouteTable::new(FAMILIES, &routes, &state);
        Ok(tokio::spawn(accept(
            listener,
            FrontDoor::new(state, table),
            None,
        )))
    }

    async fn bound_door() -> Result<(SocketAddr, JoinHandle<Result<()>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        Ok((addr, refusing_door(listener).await?))
    }

    fn head(content_length: usize, extra: &str) -> String {
        format!(
            "POST /api/hooks/execute HTTP/1.1\r\nHost: localhost\r\n\
             Content-Type: application/json\r\nContent-Length: {content_length}\r\n{extra}\r\n"
        )
    }

    fn whole_request() -> Vec<u8> {
        let mut request = head(BODY.len(), "").into_bytes();
        request.extend_from_slice(BODY);
        request
    }

    /// How a framed read ended when it did not yield a response.
    #[derive(Debug)]
    enum ReadEnd {
        Eof,
        Io,
        Malformed,
    }

    /// One connection, buffering whatever arrived past the last framed response.
    struct Client {
        stream: TcpStream,
        buffered: Vec<u8>,
    }

    impl Client {
        async fn connect(addr: SocketAddr) -> Result<Self> {
            let stream = timeout(STEP, TcpStream::connect(addr)).await??;
            Ok(Self {
                stream,
                buffered: Vec::new(),
            })
        }

        async fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            match timeout(STEP, self.stream.write_all(bytes)).await {
                Ok(written) => written,
                Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
            }
        }

        async fn fill(&mut self) -> Result<(), ReadEnd> {
            let mut chunk = [0u8; 4096];
            match timeout(STEP, self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) => Err(ReadEnd::Eof),
                Ok(Ok(n)) => {
                    self.buffered.extend_from_slice(&chunk[..n]);
                    Ok(())
                }
                Ok(Err(_)) | Err(_) => Err(ReadEnd::Io),
            }
        }

        /// The next response's status line, after reading exactly its Content-Length body.
        async fn read_framed(&mut self) -> Result<String, ReadEnd> {
            let head_end = loop {
                if let Some(at) = self.buffered.windows(4).position(|w| w == b"\r\n\r\n") {
                    break at + 4;
                }
                self.fill().await?;
            };
            let head = std::str::from_utf8(&self.buffered[..head_end])
                .map_err(|_| ReadEnd::Malformed)?
                .to_owned();
            let status = head.lines().next().unwrap_or_default().to_owned();
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .ok_or(ReadEnd::Malformed)?;
            while self.buffered.len() < head_end + length {
                self.fill().await?;
            }
            self.buffered.drain(..head_end + length);
            Ok(status)
        }

        /// Whether the server has closed the connection within `within`: a FIN or a reset.
        async fn closed_within(&mut self, within: Duration) -> Result<bool> {
            let mut byte = [0u8; 1];
            match timeout(within, self.stream.read(&mut byte)).await {
                Ok(Ok(0)) | Ok(Err(_)) => Ok(true),
                Ok(Ok(_)) => bail!("unexpected bytes after a framed response"),
                Err(_) => Ok(false),
            }
        }
    }

    fn assert_refused(status: &str, row: &str) {
        assert!(
            status.starts_with("HTTP/1.1 401"),
            "{row}: expected a 401 refusal, got status line {status:?}"
        );
    }

    /// How one late-body iteration ended.
    #[derive(Debug, PartialEq)]
    enum Outcome {
        Kept,
        Closed,
        WriteErr,
        ReadErr,
        Eof,
        Other,
    }

    async fn late_body_iteration(addr: SocketAddr) -> Result<Outcome> {
        let mut client = Client::connect(addr).await?;
        client
            .write(head(BODY.len(), "").as_bytes())
            .await
            .context("writing the head")?;
        let status = client
            .read_framed()
            .await
            .map_err(|end| anyhow::anyhow!("reading the first refusal: {end:?}"))?;
        assert_refused(&status, "first refusal");
        let closed = client.closed_within(CLOSE_OBSERVABLE).await?;
        if client.write(BODY).await.is_err() {
            return Ok(Outcome::WriteErr);
        }
        if client.write(&whole_request()).await.is_err() {
            return Ok(Outcome::WriteErr);
        }
        let outcome = match client.read_framed().await {
            Ok(status) if status.starts_with("HTTP/1.1 401") && !closed => Outcome::Kept,
            Ok(_) if closed => Outcome::Closed,
            Ok(_) => Outcome::Other,
            Err(ReadEnd::Eof) => Outcome::Eof,
            Err(ReadEnd::Io) => Outcome::ReadErr,
            Err(ReadEnd::Malformed) => Outcome::Other,
        };
        Ok(outcome)
    }

    #[tokio::test]
    async fn a_refused_request_whose_body_arrives_late_keeps_its_connection() -> Result<()> {
        let (addr, door) = bound_door().await?;
        let outcomes = timeout(ROW_BOUND, async {
            let mut outcomes = Vec::with_capacity(ITERATIONS);
            for _ in 0..ITERATIONS {
                outcomes.push(late_body_iteration(addr).await?);
            }
            anyhow::Ok(outcomes)
        })
        .await??;
        door.abort();
        let kept = outcomes.iter().filter(|o| **o == Outcome::Kept).count();
        assert_eq!(
            kept, ITERATIONS,
            "late-body connections kept {kept}/{ITERATIONS}; outcomes {outcomes:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_request_with_its_body_in_one_write_keeps_its_connection() -> Result<()> {
        let (addr, door) = bound_door().await?;
        timeout(ROW_BOUND, async {
            for iteration in 0..ITERATIONS {
                let mut client = Client::connect(addr).await?;
                for request in ["first", "second"] {
                    client.write(&whole_request()).await?;
                    let status = client.read_framed().await.map_err(|end| {
                        anyhow::anyhow!("iteration {iteration}, {request} request: {end:?}")
                    })?;
                    assert_refused(&status, request);
                }
            }
            anyhow::Ok(())
        })
        .await??;
        door.abort();
        Ok(())
    }

    #[tokio::test]
    async fn an_oversized_refused_body_is_answered_then_closed() -> Result<()> {
        let (addr, door) = bound_door().await?;
        let closed = timeout(ROW_BOUND, async {
            let mut client = Client::connect(addr).await?;
            client
                .write(head(AUTH_JSON_BODY_LIMIT + 1, "").as_bytes())
                .await?;
            let status = client
                .read_framed()
                .await
                .map_err(|end| anyhow::anyhow!("reading the refusal: {end:?}"))?;
            assert_refused(&status, "oversized");
            client.closed_within(STEP).await
        })
        .await??;
        door.abort();
        assert!(closed, "an oversized refused body left its connection open");
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_body_that_never_arrives_is_closed_after_the_drain_bound() -> Result<()> {
        let (addr, door) = bound_door().await?;
        let closed = timeout(ROW_BOUND, async {
            let mut client = Client::connect(addr).await?;
            client.write(head(BODY.len(), "").as_bytes()).await?;
            let status = client
                .read_framed()
                .await
                .map_err(|end| anyhow::anyhow!("reading the refusal: {end:?}"))?;
            assert_refused(&status, "stalled body");
            client.closed_within(Duration::from_secs(5)).await
        })
        .await??;
        door.abort();
        assert!(
            closed,
            "a refused body that never arrived held its connection past 5 s"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_request_expecting_continue_gets_no_interim_response() -> Result<()> {
        let (addr, door) = bound_door().await?;
        let closed = timeout(ROW_BOUND, async {
            let mut client = Client::connect(addr).await?;
            client
                .write(head(BODY.len(), "Expect: 100-continue\r\n").as_bytes())
                .await?;
            let status = client
                .read_framed()
                .await
                .map_err(|end| anyhow::anyhow!("reading the refusal: {end:?}"))?;
            assert!(
                !status.starts_with("HTTP/1.1 100"),
                "a 100 Continue was written before the refusal"
            );
            assert_refused(&status, "expect continue");
            client.closed_within(STEP).await
        })
        .await??;
        door.abort();
        assert!(closed, "a refused Expect request left its connection open");
        Ok(())
    }
}

/// The drain bound a door reads from its start epoch's `http_body_drain_timeout_ms`.
mod body_drain_setting {
    use std::time::Duration;

    use serde_json::{Map, Value, json};

    use crate::serve::drain::{DEFAULT_BODY_DRAIN, body_drain_from_values};

    fn values(value: Value) -> Map<String, Value> {
        let Value::Object(values) = value else {
            panic!("fixture values must be an object");
        };
        values
    }

    #[test]
    fn an_absent_or_unreadable_bound_reads_as_the_default() {
        for (label, fixture) in [
            ("absent", json!({})),
            ("null", json!({ "http_body_drain_timeout_ms": null })),
            ("string", json!({ "http_body_drain_timeout_ms": "1500" })),
            ("float", json!({ "http_body_drain_timeout_ms": 1.5 })),
        ] {
            assert_eq!(
                body_drain_from_values(&values(fixture)),
                DEFAULT_BODY_DRAIN,
                "{label}"
            );
        }
        assert_eq!(DEFAULT_BODY_DRAIN, Duration::from_millis(1000));
    }

    #[test]
    fn a_configured_bound_is_read_and_clamped_into_its_range() {
        for (configured, expected) in [(250, 250), (2000, 2000), (0, 1), (-5, 1), (60_000, 2000)] {
            assert_eq!(
                body_drain_from_values(&values(
                    json!({ "http_body_drain_timeout_ms": configured })
                )),
                Duration::from_millis(expected),
                "configured {configured}"
            );
        }
    }

    #[tokio::test]
    async fn a_door_reads_its_bound_from_the_start_epoch_and_defaults_without_a_context()
    -> anyhow::Result<()> {
        use std::sync::Arc;

        use super::{AuthState, FamilyContext, ListenerShared, door_state};

        let context = Arc::new(FamilyContext::unconfigured());
        context
            .config_publisher()
            .reload(|| async {
                anyhow::Ok(gobby_core::family::ConfigEpoch {
                    revision: 1,
                    active_values: Arc::new(values(json!({ "http_body_drain_timeout_ms": 250 }))),
                })
            })
            .await?;
        let auth = Arc::new(AuthState::new(
            "test-secret".into(),
            None,
            Default::default(),
        )?);
        let backend = "127.0.0.1:1".parse()?;
        let mut observed = Vec::new();
        for (label, door_context) in [("start epoch", Some(context)), ("no context", None)] {
            let shared = ListenerShared {
                context: door_context,
                ..ListenerShared::default()
            };
            observed.push((label, door_state(&shared, backend, false, &auth).body_drain));
        }
        assert_eq!(
            observed,
            [
                ("start epoch", Duration::from_millis(250)),
                ("no context", DEFAULT_BODY_DRAIN),
            ]
        );
        Ok(())
    }
}
