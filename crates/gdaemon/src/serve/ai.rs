//! The shared AI state slot for a daemon that owns a serve pool.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::TextGenerationService;
use gobby_ai::llm::status::{VoiceAudioStatus, VoiceStatusSource, VoiceStatusUnavailable};
use gobby_ai::{AiFamily, AiState, LocalStore};
use gobby_core::bootstrap::{HubDatabaseBootstrap, RouteBackend};
use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_core::grant::GrantBundle;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_memory::serve_handles::{DreamGeneration, GraphGeneration};
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::{SecretError, SecretStore};
use tokio::sync::watch;

use crate::family_start::{ActiveConfigSource, ConfigEpochSource};
use crate::front_door::FrontDoorState;
use crate::front_door::admission::agent::LookupError;
use crate::front_door::admission::grant::{
    FamilyGrantService, GrantContext, GrantService, GrantTable,
};
use crate::front_door::registry::surfaces;
use crate::front_door::sessions::summary_model::summary_model_port;
use crate::hook_fact_reads::StopConfirmationModel;
use gobby_core::route_family::RouteFamily;

mod capabilities;
mod endpoint_health;
mod generation_host;
mod native_host;
mod providers;
mod tool_chat;

pub(super) fn bind_routes(
    extensions: &mut Extensions,
    pool: &Arc<Pool>,
    home: &Path,
    machine_id: Option<&str>,
    bootstrap: &HubDatabaseBootstrap,
    mount: crate::mcp::surface::GatewayMount,
) -> anyhow::Result<&'static [&'static dyn RouteFamily<FrontDoorState>]> {
    let config = &bootstrap.front_door;
    let mut families = crate::front_door::registry::selectable(Some(pool), home);
    if let Some(memory) = extensions.get::<crate::mcp::registry_hook::ServeMemory>() {
        let slot = families
            .iter_mut()
            .find(|family| family.name() == "memory")
            .ok_or_else(|| {
                anyhow::anyhow!("Memory route installation requires the Memory family slot")
            })?;
        *slot = memory.0;
    }
    let ai_native = config.routes.get("ai") == Some(&RouteBackend::Native);
    let voice_backend = families
        .iter()
        .find(|family| family.name() == "voice")
        .map(|voice| {
            config
                .routes
                .get("voice")
                .copied()
                .unwrap_or_else(|| voice.default_backend())
        });
    let search_path = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default();
    if let Some(backend) = voice_backend {
        crate::voice_audio::bind_voice_probe(
            extensions,
            bootstrap.mode,
            backend,
            home,
            &search_path,
        );
    }
    if ai_native {
        let state = extensions
            .get::<Arc<AiState>>()
            .ok_or_else(|| anyhow::anyhow!("AI route installation requires the shared AI state"))?;
        let mut ai = AiFamily::new(Arc::clone(state.as_ref()));
        if let (Some(database_url), Some(machine)) = (
            bootstrap.database_url.as_deref(),
            machine_id.and_then(|id| uuid::Uuid::parse_str(id).ok()),
        ) {
            ai = ai.with_chat_service(Arc::new(tool_chat::HubChat::new(
                Arc::clone(state.as_ref()),
                pool,
                home,
                database_url,
                machine,
            )));
        }
        if voice_backend == Some(RouteBackend::Native) {
            ai = ai.with_voice_source(Arc::new(HubVoiceStatus {
                pool: Arc::clone(pool),
                deployment_token: gobby_core::grant::deployment_token(home),
                home: home.to_owned(),
                search_path,
            }));
        }
        let ai_slot = families
            .iter_mut()
            .find(|family| family.name() == "ai")
            .ok_or_else(|| anyhow::anyhow!("AI route installation requires the AI family slot"))?;
        endpoint_health::install(extensions, ai.endpoint_rows());
        *ai_slot = Box::leak(Box::new(ai));
    }
    providers::select(&mut families, extensions, &config.routes);
    let families = mount.families(&families);
    for name in crate::front_door::routes::unimplemented_families(&families, &config.routes) {
        tracing::warn!(
            target: super::TARGET,
            "gdaemon serve: front_door.routes.{name} requests a native backend gdaemon does not implement; proxying"
        );
    }
    if ai_native {
        install_grants(extensions, pool, home, machine_id, &families)?;
    }
    Ok(Box::leak(families.into_boxed_slice()))
}

struct HubVoiceStatus {
    pool: Arc<Pool>,
    deployment_token: String,
    home: PathBuf,
    search_path: Vec<PathBuf>,
}

impl VoiceStatusSource for HubVoiceStatus {
    fn status(&self) -> BoxFut<'_, Result<VoiceAudioStatus, VoiceStatusUnavailable>> {
        Box::pin(async {
            crate::voice_audio::active_voice_audio_status(
                &self.pool,
                &self.deployment_token,
                &self.home,
                &self.search_path,
            )
            .await
            .map_err(|_| VoiceStatusUnavailable)
        })
    }
}

pub(super) fn install_grants(
    extensions: &mut Extensions,
    pool: &Arc<Pool>,
    home: &Path,
    machine_id: Option<&str>,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
) -> Result<(), crate::front_door::admission::grant::GrantTableError> {
    extensions.insert(GrantTable::build(families, &surfaces())?);
    let authority: Arc<dyn GrantService> = Arc::new(HubGrantService {
        pool: Arc::clone(pool),
        home: home.to_owned(),
        deployment_token: gobby_core::grant::deployment_token(home),
        machine_id: machine_id.map(str::to_owned),
    });
    extensions.insert(FamilyGrantService {
        family: "ai",
        service: authority,
    });
    Ok(())
}

struct HubGrantService {
    pool: Arc<Pool>,
    home: PathBuf,
    deployment_token: String,
    machine_id: Option<String>,
}

impl GrantService for HubGrantService {
    fn context(&self) -> BoxFut<'_, Result<Option<GrantContext>, LookupError>> {
        Box::pin(async {
            let fence = gobby_runtime::read_grant_fence(&self.pool, &self.deployment_token)
                .await
                .map_err(|_| LookupError::Query)?;
            Ok(fence.map(|fence| GrantContext {
                deployment_token: self.deployment_token.clone(),
                fencing_epoch: fence.epoch,
                signing_secret: fence.secret,
                local_machine_id: self.machine_id.clone(),
            }))
        })
    }

    fn principal_revoked<'a>(
        &'a self,
        grant: &'a GrantBundle,
    ) -> BoxFut<'a, Result<bool, LookupError>> {
        Box::pin(async move {
            gobby_runtime::grant_principal_revoked(&self.home, &self.pool, grant)
                .await
                .map_err(|_| LookupError::Query)
        })
    }
}

#[cfg(test)]
#[path = "ai/generation_host/tests.rs"]
mod generation_host_tests;

pub(super) fn install(
    extensions: &mut Extensions,
    pool: &Arc<Pool>,
    home: &Path,
) -> Arc<dyn ConfigEpochSource> {
    Arc::new(install_generation(extensions, pool, home))
}

pub(super) fn install_for_routes(
    extensions: &mut Extensions,
    pool: &Arc<Pool>,
    home: &Path,
    machine_id: Option<&str>,
    routes: &BTreeMap<String, RouteBackend>,
) -> anyhow::Result<Arc<dyn ConfigEpochSource>> {
    if ["ai", "ai-embedding-switch"]
        .into_iter()
        .any(|name| routes.get(name) == Some(&RouteBackend::Native))
    {
        install_native(extensions, pool, home, machine_id)
    } else {
        Ok(install(extensions, pool, home))
    }
}

pub(super) struct NativeSwitchHost {
    pub(super) host: Arc<dyn AiHost>,
    pub(super) secrets: Arc<SecretStore>,
}

pub(super) fn install_native(
    extensions: &mut Extensions,
    pool: &Arc<Pool>,
    home: &Path,
    machine_id: Option<&str>,
) -> anyhow::Result<Arc<dyn ConfigEpochSource>> {
    let (snapshots, config) = watch::channel(None);
    let secrets = Arc::new(SecretStore::new(Arc::clone(pool), home.to_owned()));
    let host = Arc::new(native_host::NativeHost::new(
        config.clone(),
        secrets.clone(),
    )?);
    extensions.insert(NativeSwitchHost {
        host: host.clone(),
        secrets: secrets.clone(),
    });
    let local_store = machine_id.map(|id| LocalStore {
        pool: Arc::clone(pool),
        machine_id: id.to_owned(),
    });
    let state = AiState::with_native_services(
        config.clone(),
        secrets.clone(),
        host.clone(),
        local_store,
        host.clone(),
    );
    let (_, summary) = install_summary(extensions, &state, config.clone());
    extensions.insert(DreamGeneration(summary));
    capabilities::install(extensions, &state, config, secrets, host, home)?;
    let service = Arc::new(TextGenerationService::new(Arc::clone(&state)));
    extensions.insert(GraphGeneration(Arc::clone(&service)));
    extensions.insert_shared(service);
    extensions.insert(state);
    Ok(Arc::new(ServeConfigSource {
        active: ActiveConfigSource {
            pool: Arc::clone(pool),
            token: gobby_core::grant::deployment_token(home),
        },
        snapshots,
        invalid: AtomicBool::new(false),
    }))
}

fn install_generation(
    extensions: &mut Extensions,
    pool: &Arc<Pool>,
    home: &Path,
) -> ServeConfigSource {
    let (source, state) = install_on_host(extensions, pool, home, |config| {
        Arc::new(generation_host::GenerationHost::new(config))
    });
    let (programs, _) = install_summary(extensions, &state, source.snapshots.subscribe());
    // Graph extraction and dream planning share a Memory-specific provider breaker.
    let generation = Arc::new(TextGenerationService::new(programs));
    extensions.insert(DreamGeneration(Arc::clone(&generation)));
    extensions.insert(GraphGeneration(generation));
    source
}

fn install_summary(
    extensions: &mut Extensions,
    state: &AiState,
    config: generation_host::SnapshotReceiver,
) -> (Arc<AiState>, Arc<TextGenerationService>) {
    let summary_state = state.with_isolated_generation_host(
        Arc::new(DormantAiHost),
        Arc::new(generation_host::GenerationHost::for_summary(config)),
    );
    let service = Arc::new(TextGenerationService::new(Arc::clone(&summary_state)));
    extensions.insert(StopConfirmationModel(Arc::clone(&service)));
    extensions.insert(summary_model_port(Arc::clone(&service)));
    (summary_state, service)
}

/// Installs the shared AI state over a fixture host. Secrets stay dormant.
#[cfg(test)]
fn install_with(
    extensions: &mut Extensions,
    pool: &Arc<Pool>,
    home: &Path,
    host: Arc<dyn AiHost>,
) -> Arc<dyn ConfigEpochSource> {
    let (source, _) = install_on_host(extensions, pool, home, |_| host);
    let service = extensions.get::<TextGenerationService>().unwrap();
    extensions.insert(summary_model_port(service));
    Arc::new(source)
}

fn install_on_host(
    extensions: &mut Extensions,
    pool: &Arc<Pool>,
    home: &Path,
    host: impl FnOnce(generation_host::SnapshotReceiver) -> Arc<dyn AiHost>,
) -> (ServeConfigSource, Arc<AiState>) {
    let (snapshots, config) = watch::channel(None);
    let host = host(config.clone());
    let state = AiState::new(config, Arc::new(DormantAiHost), host);
    let service = Arc::new(TextGenerationService::new(Arc::clone(&state)));
    extensions.insert_shared(service);
    extensions.insert(Arc::clone(&state));
    let source = ServeConfigSource {
        active: ActiveConfigSource {
            pool: Arc::clone(pool),
            token: gobby_core::grant::deployment_token(home),
        },
        snapshots,
        invalid: AtomicBool::new(false),
    };
    (source, state)
}

struct ServeConfigSource {
    active: ActiveConfigSource,
    snapshots: watch::Sender<Option<Arc<AiConfigSnapshot>>>,
    invalid: AtomicBool,
}

impl ConfigEpochSource for ServeConfigSource {
    fn read(&self) -> BoxFut<'_, anyhow::Result<ConfigEpoch>> {
        Box::pin(async move {
            Ok(publish_polled_ai_config(
                self.active.load().await?,
                &self.active.token,
                &self.snapshots,
                &self.invalid,
            ))
        })
    }
}

fn publish_polled_ai_config(
    active: Option<ActiveState>,
    token: &str,
    snapshots: &watch::Sender<Option<Arc<AiConfigSnapshot>>>,
    invalid: &AtomicBool,
) -> ConfigEpoch {
    // A poll of the same durable revision preserves the authority of active exchanges.
    if let Some(active) = active.as_ref()
        && snapshots
            .borrow()
            .as_ref()
            .is_some_and(|snapshot| snapshot.revision() == active.revision)
    {
        return ConfigEpoch {
            revision: active.revision,
            active_values: Arc::new(active.document.active_values.clone()),
        };
    }
    publish_ai_config(active, token, snapshots, invalid)
}

fn publish_ai_config(
    active: Option<ActiveState>,
    token: &str,
    snapshots: &watch::Sender<Option<Arc<AiConfigSnapshot>>>,
    invalid: &AtomicBool,
) -> ConfigEpoch {
    let Some(active) = active else {
        invalid.store(false, Ordering::Relaxed);
        snapshots.send_replace(None);
        return ConfigEpoch::unpublished();
    };
    let epoch = ConfigEpoch {
        revision: active.revision,
        active_values: Arc::new(active.document.active_values.clone()),
    };
    let snapshot = match AiConfigSnapshot::from_active(active, token) {
        Ok(snapshot) => {
            invalid.store(false, Ordering::Relaxed);
            Some(Arc::new(snapshot))
        }
        Err(_) => {
            if invalid.swap(true, Ordering::Relaxed) {
                tracing::debug!(
                    revision = epoch.revision,
                    "active AI configuration is invalid"
                );
            } else {
                tracing::warn!(
                    revision = epoch.revision,
                    "active AI configuration is invalid"
                );
            }
            None
        }
    };
    snapshots.send_replace(snapshot);
    epoch
}

// Native activation also requires a separately reviewed effect-capable host.
struct DormantAiHost;

impl AiHost for DormantAiHost {
    fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async { Err(TransportError::Other("AI HTTP transport is dormant".into())) })
    }

    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        Box::pin(async { Err(CommandError::Other("AI process host is dormant".into())) })
    }

    fn which(&self, _name: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

impl SecretSource for DormantAiHost {
    fn open_sealed<'a>(
        &'a self,
        _token: &'a str,
        _aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        Box::pin(async { Err(SecretError::Unavailable) })
    }

    fn secret<'a>(&'a self, _name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Err(SecretError::Unavailable) })
    }
}

/// A host whose HTTP hop is a preconfigured granted transport; its process seam stays dormant.
/// No production path binds one yet, so it exists only for the binding proof.
#[cfg(test)]
struct HttpAiHost {
    http: crate::ai_transport::AiHttpTransport,
}

#[cfg(test)]
impl HttpAiHost {
    fn new(http: crate::ai_transport::AiHttpTransport) -> Self {
        Self { http }
    }

    /// Retires the binding: requests in flight end and later ones are refused.
    fn close(&self) {
        self.http.close();
    }
}

#[cfg(test)]
impl AiHost for HttpAiHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        self.http.send(request)
    }

    fn run(
        &self,
        argv: &[&str],
        timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        DormantAiHost.run(argv, timeout)
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        DormantAiHost.which(name)
    }

    fn jitter(&self, low: f64, high: f64) -> f64 {
        DormantAiHost.jitter(low, high)
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::net::SocketAddr;

    use axum::http::{Method, Request, StatusCode};
    use gobby_ai::host::HostTimeouts;
    use gobby_ai::{AiFamily, EndpointHealthHttp};
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::config::embedding_keys;
    use gobby_core::family::lifecycle::{
        ActivationEntry, StopMode, activate_families, deactivate_families,
    };
    use gobby_core::family::{ContextParts, FamilyContext, config_channel};
    use gobby_sessions::ports::{SummaryModelFailure, SummaryModelPort, SummaryModelRequest};
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;
    use tokio::time::{Instant, timeout};

    use super::*;
    use crate::ai_transport::{AiHttpTransport, Destination, PeerScope, Resolve, TRANSPORT_CLOSED};
    use crate::front_door::registry::{FAMILIES, activation_plan};
    use crate::front_door::tls::pinned_client_config;

    const HTTP_FIXTURE_LIMIT: Duration = Duration::from_secs(2);

    struct FixtureResolver;

    impl Resolve for FixtureResolver {
        fn resolve<'a>(
            &'a self,
            _host: &'a str,
            _port: u16,
        ) -> BoxFut<'a, io::Result<Vec<SocketAddr>>> {
            Box::pin(async { Err(io::Error::other("fixture does not perform DNS")) })
        }
    }

    fn fixture_transport(origin: &str) -> AiHttpTransport {
        let cert = rcgen::generate_simple_self_signed(vec!["fixture.invalid".into()]).unwrap();
        AiHttpTransport::new(
            vec![Destination::new(origin, PeerScope::Loopback).expect("fixture origin")],
            Arc::new(FixtureResolver),
            pinned_client_config(cert.cert.pem().as_bytes()).expect("fixture certificate"),
            64,
        )
    }

    fn http_fixture(origin: &str) -> (Arc<AiState>, Arc<HttpAiHost>, Arc<dyn ConfigEpochSource>) {
        let home = tempfile::tempdir().expect("temporary daemon home");
        let pool = Arc::new(
            crate::native_pools::build_serve("postgresql://test@127.0.0.1:9/gobby")
                .expect("unopened serve pool"),
        );
        let host = Arc::new(HttpAiHost::new(fixture_transport(origin)));
        let mut extensions = Extensions::new();
        let source = install_with(&mut extensions, &pool, home.path(), host.clone());
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let ctx = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let ai = ctx.extension::<Arc<AiState>>().expect("shared AI state");
        (Arc::clone(ai.as_ref()), host, source)
    }

    fn http_fixture_request(origin: &str) -> HostRequest {
        HostRequest {
            method: Method::GET,
            url: format!("{origin}/models"),
            headers: Default::default(),
            body: Default::default(),
            timeouts: HostTimeouts {
                connect: HTTP_FIXTURE_LIMIT,
                read: HTTP_FIXTURE_LIMIT,
            },
        }
    }

    async fn receive_http_fixture_request(
        listener: &TcpListener,
        request_line: &[u8],
    ) -> TcpStream {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut chunk = [0; 512];
        while request.len() < 4096 {
            let count = stream.read(&mut chunk).await.unwrap();
            assert!(count > 0, "fixture connection closed before the request");
            request.extend_from_slice(&chunk[..count]);
            if request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                assert!(request.starts_with(request_line));
                return stream;
            }
        }
        panic!("fixture request exceeded its read budget");
    }

    #[tokio::test]
    async fn bound_http_host_is_reached_through_shared_ai_state() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (ai, _host, _source) = http_fixture(&origin);

        let (result, served) = tokio::join!(
            ai.host().send(http_fixture_request(&origin)),
            timeout(HTTP_FIXTURE_LIMIT, async {
                let mut stream =
                    receive_http_fixture_request(&listener, b"GET /models HTTP/1.1\r\n").await;
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await
            })
        );

        let response = result.expect("the explicitly bound transport serves its fixture");
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.body.as_ref(), b"ok");
        served.expect("fixture served the request").unwrap();
    }

    #[tokio::test]
    async fn retiring_bound_http_host_closes_shared_state_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (ai, host, _source) = http_fixture(&origin);
        let mut send = ai.host().send(http_fixture_request(&origin));
        let mut stream = tokio::select! {
            result = &mut send => panic!("bound host completed before the fixture responded: {result:?}"),
            stream = timeout(HTTP_FIXTURE_LIMIT, receive_http_fixture_request(&listener, b"GET /models HTTP/1.1\r\n")) => {
                stream.expect("fixture received the bound request")
            }
        };

        host.close();

        let closed = TransportError::Other(TRANSPORT_CLOSED.into());
        assert_eq!(
            timeout(HTTP_FIXTURE_LIMIT, send)
                .await
                .unwrap()
                .unwrap_err(),
            closed
        );
        assert_eq!(
            timeout(HTTP_FIXTURE_LIMIT, stream.read(&mut [0; 1]))
                .await
                .unwrap()
                .unwrap(),
            0
        );
        assert_eq!(
            ai.host()
                .send(http_fixture_request(&origin))
                .await
                .unwrap_err(),
            closed
        );
    }

    struct HealthHttpFixture {
        transport: AiHttpTransport,
        seen: mpsc::UnboundedSender<Arc<AiConfigSnapshot>>,
    }

    impl EndpointHealthHttp for HealthHttpFixture {
        fn send(
            &self,
            snapshot: Arc<AiConfigSnapshot>,
            _: String,
            request: HostRequest,
        ) -> BoxFut<'_, Result<HostResponse, TransportError>> {
            self.seen
                .send(snapshot)
                .expect("fixture captures the probe snapshot");
            self.transport.send(request)
        }
    }

    #[tokio::test]
    async fn endpoint_health_reaches_granted_loopback_with_exact_snapshot() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let active = active_state(
            1,
            json!({
                (embedding_keys::AI_MODEL): "synthetic-embed",
                (embedding_keys::AI_DIM): 2,
                "ai.generation.endpoints.synthetic.protocol": "openai-compatible",
                "ai.generation.endpoints.synthetic.api_base": format!("{origin}/v1"),
                "ai.generation.endpoints.synthetic.model": "synthetic-model",
            }),
        );
        let snapshot = Arc::new(AiConfigSnapshot::from_active(active, "health-fixture").unwrap());
        let (_publisher, config) = watch::channel(Some(Arc::clone(&snapshot)));
        let (seen, mut observations) = mpsc::unbounded_channel();
        let dormant = Arc::new(DormantAiHost);
        let state = AiState::with_endpoint_health_http(
            config,
            dormant.clone(),
            dormant,
            Arc::new(HealthHttpFixture {
                transport: fixture_transport(&origin),
                seen,
            }),
        );
        let entries: [ActivationEntry<()>; 1] = [ActivationEntry {
            family: Box::leak(Box::new(AiFamily::new(state))),
            backend: RouteBackend::Native,
        }];
        activate_families(&entries, &FamilyContext::unconfigured(), HTTP_FIXTURE_LIMIT)
            .await
            .expect("endpoint health owner activates");
        let served = timeout(HTTP_FIXTURE_LIMIT, async {
            let mut stream =
                receive_http_fixture_request(&listener, b"GET /v1/models HTTP/1.1\r\n").await;
            let catalog = br#"{"data":[{"id":"synthetic-model"}]}"#;
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                catalog.len()
            );
            stream.write_all(headers.as_bytes()).await?;
            stream.write_all(catalog).await
        })
        .await;
        let failures = deactivate_families(
            &entries,
            StopMode::Stop,
            Instant::now() + HTTP_FIXTURE_LIMIT,
        )
        .await;
        assert!(failures.is_empty(), "endpoint health owner stops");
        served
            .expect("endpoint health reached the loopback fixture")
            .unwrap();
        let observed = observations
            .try_recv()
            .expect("sender received the snapshot");
        assert!(Arc::ptr_eq(&observed, &snapshot), "exact sampled snapshot");
    }

    #[tokio::test]
    async fn serve_context_exposes_shared_ai_without_claiming_generation() {
        let home = tempfile::tempdir().expect("temporary daemon home");
        let pool = Arc::new(
            crate::native_pools::build_serve("postgresql://test@127.0.0.1:9/gobby")
                .expect("unopened serve pool"),
        );
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let mut extensions = Extensions::new();
        let _source = install(&mut extensions, &pool, home.path());
        let ctx = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });

        let ai = ctx
            .extension::<Arc<AiState>>()
            .expect("the serve context exposes shared AI state");
        let second = ctx
            .extension::<Arc<AiState>>()
            .expect("another consumer sees the same state");
        assert!(Arc::ptr_eq(ai.as_ref(), second.as_ref()));
        assert!(ai.config().is_none(), "config starts unpublished");
        let timeout = Duration::from_secs(1);
        let http = ai
            .host()
            .send(HostRequest {
                method: Method::POST,
                url: "http://127.0.0.1:9/synthetic".into(),
                headers: Default::default(),
                body: Default::default(),
                timeouts: HostTimeouts {
                    connect: timeout,
                    read: timeout,
                },
            })
            .await;
        assert!(
            matches!(http, Err(TransportError::Other(message)) if message == "AI HTTP transport is dormant")
        );
        let command = ai.host().run(&["synthetic-program"], timeout).await;
        assert!(
            matches!(command, Err(CommandError::Other(message)) if message == "AI process host is dormant")
        );
        assert!(matches!(
            ai.secrets().secret("synthetic").await,
            Err(SecretError::Unavailable)
        ));

        let plan = activation_plan(FAMILIES, &Default::default());
        let ai = plan
            .iter()
            .find(|entry| entry.family.name() == "ai")
            .expect("the dormant family is registered");
        assert_eq!(ai.backend, RouteBackend::Proxy);
        let (request, _) = Request::post("/api/llm/generate")
            .body(())
            .expect("synthetic generation request")
            .into_parts();
        assert!(!ai.family.claims(&request));
    }

    #[tokio::test]
    async fn serve_context_exposes_the_summary_model_over_shared_generation() {
        let home = tempfile::tempdir().expect("temporary daemon home");
        let pool = Arc::new(
            crate::native_pools::build_serve("postgresql://test@127.0.0.1:9/gobby")
                .expect("unopened serve pool"),
        );
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let mut extensions = Extensions::new();
        let _source = install(&mut extensions, &pool, home.path());
        let ctx = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(pool),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions,
        });

        let port = ctx
            .extension::<SummaryModelPort>()
            .expect("the serve context exposes the summary model");
        let generated = port
            .0
            .generate(SummaryModelRequest {
                prompt: "synthetic transcript".into(),
                system_prompt: "synthetic system".into(),
                caller: "synthetic",
                feature: json!({"profile": "synthetic", "candidates": ["synthetic/one"]}),
            })
            .await;
        assert!(
            matches!(generated, Err(SummaryModelFailure::Unavailable(_))),
            "unpublished AI config defers the summary without spending an attempt: {generated:?}"
        );
    }

    #[test]
    fn ai_config_rejection_preserves_the_general_epoch_and_clears_the_snapshot() {
        let (snapshots, config) = watch::channel(None);
        let rejected = AtomicBool::new(false);
        let valid = json!({
            (embedding_keys::AI_MODEL): "synthetic-embed",
            (embedding_keys::AI_DIM): 2,
        });
        let epoch = publish_ai_config(
            Some(active_state(1, valid)),
            "fixture",
            &snapshots,
            &rejected,
        );
        assert_eq!(epoch.revision, 1);
        assert_eq!(config.borrow().as_ref().map(|s| s.revision()), Some(1));

        let invalid = json!({(embedding_keys::AI_DIM): "invalid", "test.value": true});
        let epoch = publish_ai_config(
            Some(active_state(2, invalid)),
            "fixture",
            &snapshots,
            &rejected,
        );
        assert_eq!(epoch.revision, 2);
        assert_eq!(epoch.active_values.get("test.value"), Some(&json!(true)));
        assert!(config.borrow().is_none());
        assert!(rejected.load(Ordering::Relaxed));

        let epoch = publish_ai_config(None, "fixture", &snapshots, &rejected);
        assert_eq!(epoch, ConfigEpoch::unpublished());
        assert!(!rejected.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn native_embedding_host_routes_only_the_active_configured_origin() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (publisher, mut config) = watch::channel(None);
        let rejected = AtomicBool::new(false);
        let values = json!({
            (embedding_keys::AI_API_BASE): format!("{origin}/v1"),
            (embedding_keys::AI_DIM): 2,
            (embedding_keys::AI_MODEL): "synthetic",
        });
        publish_ai_config(
            Some(active_state(1, values.clone())),
            "fixture",
            &publisher,
            &rejected,
        );
        let initial = config
            .borrow_and_update()
            .clone()
            .expect("fixture snapshot");
        publish_polled_ai_config(
            Some(active_state(1, values)),
            "fixture",
            &publisher,
            &rejected,
        );
        assert!(
            !config.has_changed().unwrap(),
            "a repeated poll preserves the active authority"
        );
        assert!(Arc::ptr_eq(config.borrow().as_ref().unwrap(), &initial));
        let host = native_host::NativeHost::new(config, Arc::new(DormantAiHost)).unwrap();

        let mut refused = http_fixture_request(&origin);
        refused.url = format!("{origin}/unconfigured/models");
        assert!(matches!(
            AiHost::send(&host, refused).await,
            Err(TransportError::Other(message)) if message == crate::ai_transport::REFUSED_DESTINATION
        ));
        let mut request = http_fixture_request(&origin);
        request.url = format!("{origin}/v1/models");
        let (answer, served) = tokio::join!(
            AiHost::send(&host, request),
            timeout(HTTP_FIXTURE_LIMIT, async {
                let mut stream =
                    receive_http_fixture_request(&listener, b"GET /v1/models HTTP/1.1\r\n").await;
                stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await
            })
        );
        assert_eq!(answer.unwrap().body.as_ref(), b"ok");
        served
            .expect("configured request reached only the fixture")
            .unwrap();
    }

    pub(super) fn active_state(revision: i64, values: Value) -> ActiveState {
        ActiveState {
            revision,
            document: serde_json::from_value(json!({
                "desired_values": {},
                "active_values": values,
                "desired_overrides": {},
                "pending_restart_keys": [],
                "failed_live_keys": {},
                "desired_bindings": {},
                "active_bindings": {},
            }))
            .expect("synthetic active state"),
        }
    }
}
