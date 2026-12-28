//! Native replay of the recorded embedding-switch HTTP rows.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use axum::{
    Json, Router,
    body::Body,
    extract::{Path as RoutePath, State},
    http::{Method, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::switch::coordinator::{
    EmbeddingSwitchCoordinator, SwitchRun, SwitchRunInput, SwitchRunner,
};
use gobby_ai::switch::{NativeSwitchRunner, SwitchRouteInputs};
use gobby_core::admission::AgentClaims;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::config::{EmbeddingConfig, QdrantConfig};
use gobby_core::embedding_generation::{CollectionRebuildSeam, EmbeddingGenerationError};
use gobby_core::family::{
    ConfigEpoch, ContextParts, Extensions, FamilyContext, StartForm, config_channel,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::proxy::client_for;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_runtime::secrets::SecretStore;
use gobby_test_support::corpus_v2::RESPONSE_HEADER_ALLOWLIST;
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, mint_session_token, write_capability_signing_key,
};
use gobby_test_support::hub_guard::{HARNESS_DATABASE_PREFIX, check_derived_url, run_database_pid};
use gobby_test_support::ports;
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;

use crate::fixture_database::ready_database;

use super::corpus::{Case, load_manifest};
use super::db_delta::{Row, table_delta};
use super::differential::Observation;
use super::normalize::Window;
use super::{Replay, classify, no_waivers, open_window, v3_manifest};

const SIGNING_KEY: [u8; 32] = [0x32; 32];
const PROJECT: &str = "ad020000-0000-4000-8000-000000000001";
const MACHINE: &str = "ad020000-0000-4000-8000-000000000002";
const SESSION: &str = "ad020000-0000-4000-8000-000000000003";
const RUN: &str = "ad020000-0000-4000-8000-000000000004";
const PROVIDER_URL: &str = "http://127.0.0.1:9";
const JOURNAL: &str = "ai.embeddings.switch_run";
const COMPLETED: &str = "ai.embeddings.completed_switch";
const CHILD_RECIPE: &str = "GOBBY_SWITCH_REPLAY_CHILD_RECIPE";
const LIMIT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct ProviderTrace {
    calls: Vec<Value>,
    commands: Vec<Value>,
    replies: Vec<Value>,
}

struct FixtureProvider(Mutex<ProviderTrace>, Option<PathBuf>);

impl FixtureProvider {
    fn new(group: &Value, child_marker: Option<PathBuf>) -> Self {
        let mut replies = group["loopback_fakes"]["switch"]["replies"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        replies.retain(|reply| {
            reply["before_case"] != true
                || (child_marker.is_some()
                    && reply["body"]["data"][0]["embedding"]
                        .as_array()
                        .is_some_and(|vector| vector.len() == 1024))
        });
        Self(
            Mutex::new(ProviderTrace {
                replies,
                ..ProviderTrace::default()
            }),
            child_marker,
        )
    }
}

impl AiHost for FixtureProvider {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            let path = request
                .url
                .strip_prefix(PROVIDER_URL)
                .filter(|path| path.starts_with('/'))
                .ok_or_else(|| {
                    TransportError::Other("provider request left the fixture origin".into())
                })?;
            let body = if request.body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&request.body)
                    .map_err(|error| TransportError::Other(error.to_string()))?
            };
            let (status, reply, hold) = {
                let mut trace = self.0.lock().unwrap();
                trace.calls.push(json!({
                    "fake": "switch", "method": request.method.as_str(), "path": path,
                    "query": {}, "body": body,
                    "content_type": request.headers.get("content-type").and_then(|value| value.to_str().ok()),
                }));
                let found = trace.replies.iter().position(|reply| {
                    reply["method"] == request.method.as_str() && reply["path"] == path
                });
                let reply = found.map(|index| {
                    if path == "/v1/models" {
                        trace.replies[index].clone()
                    } else {
                        trace.replies.remove(index)
                    }
                });
                match reply {
                    Some(reply) => (
                        reply["status"].as_u64().map_or(StatusCode::OK, |code| {
                            StatusCode::from_u16(code as u16).unwrap()
                        }),
                        reply["body"].clone(),
                        reply["hold"] == true,
                    ),
                    None => (StatusCode::NOT_FOUND, Value::Null, false),
                }
            };
            if hold {
                if let Some(marker) = &self.1 {
                    std::fs::write(marker, b"provider held")
                        .map_err(|error| TransportError::Other(error.to_string()))?;
                }
                std::future::pending::<()>().await;
            }
            Ok(HostResponse {
                status,
                headers: Default::default(),
                body: reply.to_string().into(),
            })
        })
    }

    fn run(&self, argv: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        if let Some((name, args)) = argv.split_first() {
            self.0
                .lock()
                .unwrap()
                .commands
                .push(json!({"name": name, "argv": args}));
        }
        Box::pin(async { Err(CommandError::NotFound) })
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

struct EmptyProjection;

impl CollectionRebuildSeam for EmptyProjection {}

struct GraphEntity {
    label: &'static str,
    active: Option<Vec<u8>>,
    staged: Option<Vec<u8>>,
}

struct PromotedGraph {
    entities: Vec<GraphEntity>,
    index_dim: usize,
    calls: usize,
    target_model: String,
    target_dim: usize,
}

impl PromotedGraph {
    fn vector(dim: usize, offset: usize) -> Vec<u8> {
        let mut vector = vec![0; dim];
        vector[offset] = 1;
        vector
    }

    fn new(active_dim: usize, target_model: String, target_dim: usize) -> Self {
        Self {
            entities: [
                ("current", Self::vector(target_dim, 1), None),
                ("obsolete", Self::vector(active_dim, 0), None),
                (
                    "staged",
                    Self::vector(active_dim, 0),
                    Some(Self::vector(target_dim, 0)),
                ),
            ]
            .into_iter()
            .map(|(label, active, staged)| GraphEntity {
                label,
                active: Some(active),
                staged,
            })
            .collect(),
            index_dim: active_dim,
            calls: 0,
            target_model,
            target_dim,
        }
    }

    fn snapshot(&self) -> anyhow::Result<Value> {
        anyhow::ensure!(self.calls == 1, "switch never replayed graph promotion");
        let entities: Vec<_> = self.entities.iter().map(|entity| json!({
            "label": entity.label,
            "embedding_dim": entity.active.as_ref().map(Vec::len),
            "embedding_matches_expected": entity.active.as_ref().map(|vector| {
                *vector == Self::vector(self.target_dim, usize::from(entity.label == "current"))
            }),
            "staged_dim": entity.staged.as_ref().map(Vec::len),
            "staged_vector_absent": entity.staged.is_none(),
        })).collect();
        Ok(json!({"entities": entities, "index_dims": [self.index_dim]}))
    }
}

struct PromotedGraphProjection(Mutex<PromotedGraph>);

impl CollectionRebuildSeam for PromotedGraphProjection {
    fn promote<'a>(
        &'a self,
        target: &'a EmbeddingConfig,
    ) -> BoxFut<'a, Result<(), EmbeddingGenerationError>> {
        Box::pin(async move {
            let mut graph = self.0.lock().unwrap();
            if target.model != graph.target_model {
                return Err(EmbeddingGenerationError::InvalidSnapshot);
            }
            graph.calls += 1;
            let target_dim = graph.target_dim;
            for entity in &mut graph.entities {
                if let Some(staged) = entity.staged.take() {
                    entity.active = Some(staged);
                }
                if entity
                    .active
                    .as_ref()
                    .is_some_and(|vector| vector.len() != target_dim)
                {
                    entity.active = None;
                }
            }
            graph.index_dim = target_dim;
            Ok(())
        })
    }
}

#[derive(Default)]
struct VectorStore {
    collections: BTreeMap<String, u64>,
    aliases: BTreeMap<String, String>,
}

impl VectorStore {
    fn seed(group: &Value) -> serde_json::Result<Self> {
        let fields = &group["qdrant"];
        Ok(Self {
            collections: fields
                .get("collections")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default(),
            aliases: fields
                .get("aliases")
                .cloned()
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_default(),
        })
    }

    fn aliases(&self) -> Vec<Value> {
        self.aliases
            .iter()
            .map(|(name, target)| json!({"alias_name": name, "collection_name": target}))
            .collect()
    }

    fn snapshot(&self) -> Value {
        let collections: Vec<_> = self
            .collections
            .keys()
            .map(|name| json!({"name": name, "points_count": 0}))
            .collect();
        json!({"aliases": self.aliases(), "collections": collections})
    }

    fn update_aliases(&mut self, body: &Value) -> bool {
        let Some(actions) = body["actions"].as_array() else {
            return false;
        };
        let mut aliases = self.aliases.clone();
        for action in actions {
            if let Some(name) = action["delete_alias"]["alias_name"].as_str() {
                if aliases.remove(name).is_none() {
                    return false;
                }
            } else if let (Some(name), Some(target)) = (
                action["create_alias"]["alias_name"].as_str(),
                action["create_alias"]["collection_name"].as_str(),
            ) {
                if self.collections.contains_key(name)
                    || !self.collections.contains_key(target)
                    || aliases.contains_key(name)
                {
                    return false;
                }
                aliases.insert(name.to_owned(), target.to_owned());
            } else {
                return false;
            }
        }
        self.aliases = aliases;
        true
    }
}

type SharedVectors = Arc<Mutex<VectorStore>>;

fn vector_answer(status: StatusCode, result: Value) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"result": result})))
}

async fn vector_collection(
    State(store): State<SharedVectors>,
    RoutePath(name): RoutePath<String>,
    method: Method,
    data: Option<Json<Value>>,
) -> (StatusCode, Json<Value>) {
    let mut store = store.lock().unwrap();
    let size = store.collections.get(&name).copied();
    match method {
        Method::GET => match size {
            Some(size) => vector_answer(
                StatusCode::OK,
                json!({"config": {"params": {"vectors": {"size": size, "distance": "Cosine"}}}, "points_count": 0}),
            ),
            None => vector_answer(StatusCode::NOT_FOUND, Value::Null),
        },
        Method::PUT if size.is_none() && !store.aliases.contains_key(&name) => {
            let Some(size) = data
                .as_ref()
                .and_then(|data| data["vectors"]["size"].as_u64())
            else {
                return vector_answer(StatusCode::BAD_REQUEST, Value::Null);
            };
            store.collections.insert(name, size);
            vector_answer(StatusCode::OK, json!(true))
        }
        Method::DELETE if !store.aliases.values().any(|target| target == &name) => {
            match store.collections.remove(&name) {
                Some(_) => vector_answer(StatusCode::OK, json!(true)),
                None => vector_answer(StatusCode::NOT_FOUND, Value::Null),
            }
        }
        _ => vector_answer(StatusCode::CONFLICT, Value::Null),
    }
}

fn vector_router(store: SharedVectors) -> Router {
    Router::new()
        .route(
            "/aliases",
            get(|State(store): State<SharedVectors>| async move {
                vector_answer(
                    StatusCode::OK,
                    json!({"aliases": store.lock().unwrap().aliases()}),
                )
            }),
        )
        .route(
            "/collections",
            get(|State(store): State<SharedVectors>| async move {
                let collections: Vec<_> = store
                    .lock()
                    .unwrap()
                    .collections
                    .keys()
                    .map(|name| json!({"name": name}))
                    .collect();
                vector_answer(StatusCode::OK, json!({"collections": collections}))
            }),
        )
        .route(
            "/collections/aliases",
            post(
                |State(store): State<SharedVectors>, Json(data): Json<Value>| async move {
                    if store.lock().unwrap().update_aliases(&data) {
                        vector_answer(StatusCode::OK, json!(true))
                    } else {
                        vector_answer(StatusCode::CONFLICT, Value::Null)
                    }
                },
            ),
        )
        .route(
            "/collections/{name}",
            get(vector_collection)
                .put(vector_collection)
                .delete(vector_collection),
        )
        .with_state(store)
}

struct Boundary {
    method: Method,
    path: String,
    after: bool,
    reached: Notify,
    release: Notify,
}

type CrashGate = Arc<Mutex<Option<Arc<Boundary>>>>;

struct CrashVectors<'a> {
    endpoint: SocketAddr,
    gate: &'a CrashGate,
    store: &'a SharedVectors,
}

async fn vector_boundary(
    State(gate): State<CrashGate>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let hit = {
        let mut gate = gate.lock().unwrap();
        let path = request.uri().path().replace("%40", "@");
        if gate
            .as_ref()
            .is_some_and(|boundary| request.method() == boundary.method && path == boundary.path)
        {
            gate.take()
        } else {
            None
        }
    };
    if let Some(hit) = hit.as_ref().filter(|hit| !hit.after) {
        hit.reached.notify_one();
        hit.release.notified().await;
        return vector_answer(StatusCode::SERVICE_UNAVAILABLE, Value::Null).into_response();
    }
    let response = next.run(request).await;
    if let Some(hit) = hit.filter(|_| response.status().is_success()) {
        hit.reached.notify_one();
        hit.release.notified().await;
    }
    response
}

#[derive(Deserialize, Serialize)]
struct ChildRecipe {
    home: PathBuf,
    database_url: String,
    database_name: String,
    vectors: SocketAddr,
    group: Value,
    request: Value,
    pause_provider: bool,
}

fn replay_vector_url(vectors: SocketAddr) -> anyhow::Result<String> {
    anyhow::ensure!(
        vectors.ip().is_loopback()
            && vectors.port() != 0
            && !gobby_test_support::hub_guard::SHARED_PORTS.contains(&vectors.port()),
        "invalid replay vector endpoint"
    );
    Ok(format!("http://{vectors}"))
}

/// Binds the fixture vector server on a kernel-chosen loopback port that [`replay_vector_url`]
/// accepts. A port gtest-support's picker excludes (a shared or hub port) stays bound while the
/// next one is taken, so the kernel cannot hand it back, and the kept listener is never dropped
/// and rebound.
async fn vector_listener() -> anyhow::Result<tokio::net::TcpListener> {
    let mut passed_over = Vec::new();
    loop {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        if !ports::is_excluded(listener.local_addr()?.port()) {
            return Ok(listener);
        }
        passed_over.push(listener);
    }
}

fn replay_pool(url: &str) -> anyhow::Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        url,
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-switch-replay-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

fn mutation_door(
    home: &Path,
    pool: Arc<Pool>,
    provider: Arc<FixtureProvider>,
    vectors: SocketAddr,
    key: &str,
    memory: Arc<dyn CollectionRebuildSeam>,
) -> anyhow::Result<(FrontDoor, Arc<EmbeddingSwitchCoordinator>)> {
    let host: Arc<dyn AiHost> = provider;
    let secrets = Arc::new(SecretStore::new(pool.clone(), home.to_path_buf()));
    let runner = NativeSwitchRunner::new(
        pool.clone(),
        secrets.clone(),
        host.clone(),
        QdrantConfig {
            url: Some(replay_vector_url(vectors)?),
            api_key: None,
        },
        memory,
        Arc::new(EmptyProjection),
    );
    let inputs = SwitchRouteInputs {
        runner: Arc::new(runner),
        host,
        secrets,
        deployment_token: gobby_core::grant::deployment_token(home),
    };
    let coordinator = Arc::new(inputs.coordinator(pool.clone()));
    let mut extensions = Extensions::new();
    extensions.insert(inputs);
    extensions.insert_shared(coordinator.clone());
    Ok((
        native_door(home, pool, extensions, key, false)?,
        coordinator,
    ))
}

#[cfg(target_os = "macos")]
fn replay_process_executable(pid: u32) -> anyhow::Result<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;

    let mut path = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let pid = i32::try_from(pid)?;
    // SAFETY: path owns a writable buffer of the declared size for the duration of the call.
    let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    anyhow::ensure!(len > 0, "cannot identify replay executable for PID {pid}");
    let path = CStr::from_bytes_until_nul(&path)?;
    Ok(PathBuf::from(OsStr::from_bytes(path.to_bytes())))
}

#[cfg(target_os = "linux")]
fn replay_process_executable(pid: u32) -> anyhow::Result<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .with_context(|| format!("cannot identify replay executable for PID {pid}"))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn replay_process_executable(_: u32) -> anyhow::Result<PathBuf> {
    anyhow::bail!("switch replay executable identity is unavailable on this platform")
}

fn switch_replay_crash_child() -> anyhow::Result<()> {
    use gobby_core::process_identity::process_info;

    let child_pid = std::process::id();
    let parent_pid = process_info(child_pid)
        .and_then(|process| process.parent)
        .context("identify the switch replay parent")?;
    anyhow::ensure!(
        replay_process_executable(parent_pid)?.canonicalize()?
            == replay_process_executable(child_pid)?.canonicalize()?,
        "switch replay child requires the same test executable as its parent"
    );
    // The test parent sends its disposable database and bound listener address over the
    // inherited pipe. The environment selects child mode without supplying destinations.
    let recipe: ChildRecipe = serde_json::from_reader(std::io::stdin().lock())?;
    anyhow::ensure!(
        run_database_pid(&recipe.database_name, HARNESS_DATABASE_PREFIX) == Some(parent_pid),
        "child requires its parent's disposable database"
    );
    check_derived_url(&recipe.database_url, &recipe.database_name, None)?;
    replay_vector_url(recipe.vectors)?;
    let pool = replay_pool(&recipe.database_url)?;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let provider = Arc::new(FixtureProvider::new(
                &recipe.group,
                recipe
                    .pause_provider
                    .then(|| recipe.home.join("provider-held")),
            ));
            let key = api_key_format::encode(&[7; 32]);
            let (door, coordinator) = mutation_door(
                &recipe.home,
                pool,
                provider,
                recipe.vectors,
                &key,
                Arc::new(EmptyProjection),
            )?;
            let response = send(&door, request(&recipe.request, "operator", &key)?).await?;
            anyhow::ensure!(
                response["status"] == 200
                    && matches!(
                        response["body"]["status"].as_str(),
                        Some("started" | "resumed")
                    ),
                "child switch request failed: {response}"
            );
            wait_until_idle(&coordinator).await?;
            anyhow::bail!("child switch ended before the crash barrier")
        })
}

async fn crash_at(recipe: &ChildRecipe, boundary: Option<&Boundary>) -> anyhow::Result<()> {
    let payload = serde_json::to_vec(recipe)?;
    let marker = recipe.home.join("provider-held");
    let mut child = tokio::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "http_replay::ai_switch::recorded_switch_rows_match_or_have_a_ruled_disposition",
            "--nocapture",
        ])
        .env(CHILD_RECIPE, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .context("missing switch replay child pipe")?;
    tokio::time::timeout(LIMIT, input.write_all(&payload)).await??;
    drop(input);
    let reached = tokio::time::timeout(LIMIT, async {
        if let Some(boundary) = boundary {
            boundary.reached.notified().await;
        } else {
            while !marker.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    });
    let reached = tokio::select! {
        status = child.wait() => anyhow::bail!("switch child exited before its crash barrier: {}", status?),
        result = reached => result.context("waiting for the child crash barrier"),
    };
    let killed = child.kill().await;
    if let Some(boundary) = boundary {
        boundary.release.notify_one();
    }
    reached?;
    killed?;
    Ok(())
}

struct FixtureKey(String);

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok((hash == self.0).then(|| KeyIdentity {
                user_id: "switch-fixture-user".into(),
                machine_id: MACHINE.into(),
                key_id: "switch-fixture-key".into(),
            }))
        })
    }
}

struct FixtureAuthority {
    live: bool,
}

impl AgentAuthority for FixtureAuthority {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            Ok(self.live
                && claims.session_id == SESSION
                && claims.project_id == PROJECT
                && claims.machine_id == MACHINE
                && claims.agent_run_id.as_deref().is_none_or(|id| id == RUN))
        })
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

struct StatusOnlyRunner;

impl SwitchRunner for StatusOnlyRunner {
    fn run(&self, _: SwitchRunInput) -> SwitchRun<'_> {
        panic!("a switch status request launched the runner")
    }
}

fn native_door(
    home: &Path,
    pool: Arc<Pool>,
    extensions: Extensions,
    operator_key: &str,
    live: bool,
) -> anyhow::Result<FrontDoor> {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_path_buf(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let auth = AuthState::new(
        "switch-replay-fixture-secret".into(),
        Some(Arc::new(FixtureKey(api_key_format::hash(operator_key)))),
        Default::default(),
    )
    .expect("fixture authentication state");
    let mut state = FrontDoorState::new("127.0.0.1:9".parse()?, BackendState::Down, Arc::new(auth))
        .with_credential_home(home.to_path_buf())
        .with_agent_authority(Arc::new(FixtureAuthority { live }));
    state.client = client_for(StartForm::NoWorker);
    state.context = Arc::new(context);
    let selected = BTreeMap::from([("ai-embedding-switch".to_owned(), RouteBackend::Native)]);
    let routes = RouteTable::new(FAMILIES, &selected, &state);
    Ok(FrontDoor::new(state, routes))
}

fn request(spec: &Value, credential: &str, operator_key: &str) -> anyhow::Result<Request<Body>> {
    let method = spec["method"].as_str().context("recorded method")?;
    let path = spec["path"].as_str().context("recorded path")?;
    anyhow::ensure!(
        spec["query"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty),
        "unexpected switch query"
    );
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1:60887");
    for (name, value) in spec["headers"].as_object().context("recorded headers")? {
        builder = builder.header(
            name.as_str(),
            value.as_str().context("recorded header value")?,
        );
    }
    let token = if credential == "operator" {
        operator_key.to_owned()
    } else {
        let (kind, _) = credential
            .split_once(':')
            .context("recorded seat credential")?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_secs()
            .try_into()?;
        builder = builder
            .header("x-gobby-session-id", SESSION)
            .header("x-gobby-project-id", PROJECT);
        match kind {
            "session" => mint_session_token(&SIGNING_KEY, SESSION, PROJECT, MACHINE, now, 3600),
            "agent_run" => {
                builder = builder.header("x-gobby-agent-run-id", RUN);
                mint_agent_token(
                    &SIGNING_KEY,
                    &AgentTokenClaims {
                        session_id: SESSION,
                        project_id: PROJECT,
                        machine_id: MACHINE,
                        iat: now,
                        exp: now + 3600,
                        agent_run_id: Some(RUN),
                        managed_execution_id: None,
                        kind: Some("agent_run"),
                    },
                )
            }
            _ => anyhow::bail!("unexpected switch credential {credential}"),
        }
    };
    let mut supplied = spec["body"].clone();
    if let Some(endpoint) = supplied["api_base"]
        .as_str()
        .filter(|endpoint| endpoint.starts_with("@loopback:switch@"))
    {
        supplied["api_base"] = json!(endpoint.replace("@loopback:switch@", PROVIDER_URL));
    }
    let body = match &supplied {
        Value::Null => Body::empty(),
        Value::String(value) => Body::from(value.clone()),
        value => Body::from(value.to_string()),
    };
    Ok(builder
        .header("authorization", format!("Bearer {token}"))
        .body(body)?)
}

async fn send(door: &FrontDoor, request: Request<Body>) -> anyhow::Result<Value> {
    let response = tokio::time::timeout(
        Duration::from_secs(10),
        door.handle(request, "127.0.0.1:4100".parse()?, false),
    )
    .await?;
    let (parts, body) = response.into_parts();
    let mut headers = serde_json::Map::new();
    for &name in RESPONSE_HEADER_ALLOWLIST {
        if let Some(value) = parts.headers.get(name) {
            headers.insert(name.to_owned(), json!(value.to_str()?));
        }
    }
    let body: Value = serde_json::from_slice(&body.collect().await?.to_bytes())?;
    Ok(json!({"status": parts.status.as_u16(), "headers": headers, "body": body}))
}

fn seed_database(
    connection: &mut postgres::Client,
    corpus: &Path,
    recording: &Value,
    group: &Value,
    deployment_token: &str,
) -> anyhow::Result<bool> {
    let mut active = group["config"].as_object().cloned().unwrap_or_default();
    active
        .entry("ai.embeddings.model".to_owned())
        .or_insert(json!("synthetic-active-model"));
    active
        .entry("ai.embeddings.dim".to_owned())
        .or_insert(json!(384));
    for (key, value) in &mut active {
        if let Some(text) = value
            .as_str()
            .filter(|text| text.starts_with("@loopback:switch@"))
        {
            *value = json!(text.replace("@loopback:switch@", PROVIDER_URL));
        }
        connection.execute(
            "INSERT INTO config_store(key, value, source, is_secret, revision)
             SELECT $1, $2, 'e2e-fixture', false, revision FROM config_state WHERE id
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, source = excluded.source,
                 is_secret = excluded.is_secret, revision = excluded.revision",
            &[key, &value.to_string()],
        )?;
    }
    let document = json!({
        "active_values": active, "desired_values": {}, "desired_overrides": {},
        "pending_restart_keys": [], "failed_live_keys": {}, "desired_bindings": {},
        "active_bindings": {},
    });
    connection.execute(
        "INSERT INTO config_active_state (deployment_token, revision, state)
         SELECT $1, revision, $2::text::jsonb FROM config_state WHERE id",
        &[&deployment_token, &document.to_string()],
    )?;
    for name in group["sql"].as_array().into_iter().flatten() {
        apply_seed(connection, corpus, name.as_str().context("group SQL seed")?)?;
    }
    let mut live = false;
    for seed in recording["seed"].as_array().into_iter().flatten() {
        if let Some(name) = seed["sql"].as_str() {
            apply_seed(connection, corpus, name)?;
        } else if let Some(principal) = seed["principal"].as_object() {
            live = principal
                .get("status")
                .is_none_or(|status| status == "running");
        } else {
            anyhow::ensure!(
                ["project", "http", "hold_qdrant", "restart_daemon"]
                    .iter()
                    .any(|key| seed.get(key).is_some()),
                "unexpected switch seed"
            );
        }
    }
    Ok(live)
}

fn apply_seed(connection: &mut postgres::Client, corpus: &Path, name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        name.starts_with("catalog_ai_switch_")
            && name.ends_with(".sql")
            && !name.contains(['/', '\\']),
        "unexpected switch SQL seed {name}"
    );
    connection.batch_execute(&std::fs::read_to_string(corpus.join("seeds").join(name))?)?;
    Ok(())
}

fn config_rows(connection: &mut postgres::Client) -> anyhow::Result<Vec<Row>> {
    connection
        .query("SELECT key, value FROM config_store ORDER BY key", &[])?
        .iter()
        .map(|row| {
            let key: String = row.try_get(0)?;
            let value: String = row.try_get(1)?;
            Ok(Map::from_iter([
                ("key".to_owned(), json!(key)),
                ("value".to_owned(), json!(value)),
            ]))
        })
        .collect()
}

fn config_value(rows: &[Row], key: &str) -> anyhow::Result<Option<Value>> {
    rows.iter()
        .find(|row| row["key"] == key)
        .map(|row| {
            Ok(serde_json::from_str(
                row["value"].as_str().context("config value")?,
            )?)
        })
        .transpose()
}

fn verify_completed(rows: &[Row], vectors: &VectorStore, response: &Value) -> anyhow::Result<()> {
    let receipt =
        config_value(rows, COMPLETED)?.context("settled switch has no completion receipt")?;
    anyhow::ensure!(
        receipt["run_id"] == response["body"]["run_id"],
        "serving receipt names a different switch"
    );
    anyhow::ensure!(
        receipt["physical_names"] == json!(vectors.aliases),
        "serving receipt and physical alias targets differ"
    );
    anyhow::ensure!(
        config_value(rows, JOURNAL)?.is_none(),
        "completed switch still has a pending journal"
    );
    for (key, field) in [
        ("model", "target_model"),
        ("dim", "target_dim"),
        ("api_base", "target_api_base"),
        ("catalog_key", "catalog_key"),
        ("query_prefix", "target_query_prefix"),
    ] {
        let configured =
            config_value(rows, &format!("ai.embeddings.{key}"))?.unwrap_or(Value::Null);
        anyhow::ensure!(
            configured == receipt[field],
            "serving receipt and stored {key} differ"
        );
    }
    for target in vectors.aliases.values() {
        anyhow::ensure!(
            vectors.collections.get(target).copied() == receipt["target_dim"].as_u64(),
            "serving collection schema and committed dimension differ"
        );
    }
    Ok(())
}

fn setup_request(seed: &Value) -> Value {
    json!({"method": seed["method"], "path": seed["path"], "body": seed["body"], "headers": {}, "query": {}})
}

async fn run_crash_seed(
    case: &Case,
    group: &Value,
    seeds: &[Value],
    home: &Path,
    database: &gobby_test_support::database::RunDatabase,
    vectors: CrashVectors<'_>,
    connection: &mut postgres::Client,
) -> anyhow::Result<Vec<Row>> {
    let seed = seeds
        .iter()
        .find_map(|seed| seed.get("http"))
        .context("crash recipe request")?;
    let hold = seeds.iter().find_map(|seed| seed.get("hold_qdrant"));
    let recipe = ChildRecipe {
        home: home.to_path_buf(),
        database_url: database.url().to_owned(),
        database_name: database
            .name()
            .context("expected a disposable database")?
            .to_owned(),
        vectors: vectors.endpoint,
        request: setup_request(seed),
        group: group.clone(),
        pause_provider: hold.is_none(),
    };
    let partial_alias_case = case.name == "catalog_ai_switch_start_crash_flip_after_memory_alias";
    let boundary = hold
        .map(|hold| -> anyhow::Result<_> {
            let (method, path) = if partial_alias_case {
                (Method::POST, "/collections/aliases")
            } else {
                (
                    hold["method"]
                        .as_str()
                        .context("crash barrier method")?
                        .parse()?,
                    hold["path_prefix"].as_str().context("crash barrier path")?,
                )
            };
            let boundary = Arc::new(Boundary {
                method,
                path: path.to_owned(),
                after: false,
                reached: Notify::new(),
                release: Notify::new(),
            });
            *vectors.gate.lock().unwrap() = Some(boundary.clone());
            Ok(boundary)
        })
        .transpose()?;
    crash_at(&recipe, boundary.as_deref()).await?;
    let seed_rows = tokio::task::block_in_place(|| config_rows(connection))?;
    let journal = config_value(&seed_rows, JOURNAL)?.context("crash must retain its journal")?;
    let receipt = config_value(&seed_rows, COMPLETED)?;
    let expected_phase = match case.name.as_str() {
        "catalog_ai_switch_start_crash_staging_journal" => "staging",
        "catalog_ai_switch_start_crash_build_before_names" => "building",
        "catalog_ai_switch_start_crash_gc_delete" => "gc",
        _ => "flipping",
    };
    anyhow::ensure!(
        journal["phase"] == expected_phase,
        "crash checkpoint has the wrong durable phase: {journal}"
    );
    if expected_phase == "gc" {
        anyhow::ensure!(
            receipt
                .as_ref()
                .is_some_and(|receipt| receipt["run_id"] == journal["run_id"]),
            "GC must have the same-run completion receipt"
        );
    } else {
        anyhow::ensure!(receipt.is_none(), "completion receipt precedes flip commit");
    }
    if partial_alias_case {
        anyhow::ensure!(
            vectors.store.lock().unwrap().aliases.is_empty(),
            "pre-commit alias operation changed live aliases"
        );
        let boundary = Arc::new(Boundary {
            method: Method::POST,
            path: "/collections/aliases".into(),
            after: true,
            reached: Notify::new(),
            release: Notify::new(),
        });
        *vectors.gate.lock().unwrap() = Some(boundary.clone());
        crash_at(&recipe, Some(&boundary)).await?;
        let rows = tokio::task::block_in_place(|| config_rows(connection))?;
        let checkpoint =
            config_value(&rows, JOURNAL)?.context("alias commit preserves the journal")?;
        anyhow::ensure!(
            checkpoint["phase"] == "flipping" && config_value(&rows, COMPLETED)?.is_none(),
            "alias commit advanced the database before completion"
        );
        anyhow::ensure!(
            json!(vectors.store.lock().unwrap().aliases) == checkpoint["physical_names"],
            "atomic alias operation did not install both target aliases"
        );
    }
    Ok(seed_rows)
}

fn config_delta(
    case: &Case,
    before: &[Row],
    after: &[Row],
    window: &Window,
) -> anyhow::Result<Vec<Value>> {
    case.db_delta
        .iter()
        .map(|entry| {
            anyhow::ensure!(
                entry["table"] == "config_store",
                "unexpected switch delta table"
            );
            let selected = |rows: &[Row]| {
                rows.iter()
                    .filter_map(|row| {
                        if entry["where"].as_object().is_some_and(|filter| {
                            filter
                                .iter()
                                .any(|(key, value)| row.get(key) != Some(value))
                        }) {
                            return None;
                        }
                        Some(
                            row.iter()
                                .filter(|(key, _)| {
                                    entry["columns"].as_array().is_some_and(|columns| {
                                        columns.iter().any(|column| column == *key)
                                    })
                                })
                                .map(|(key, value)| (key.clone(), value.clone()))
                                .collect::<Row>(),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            table_delta(&selected(before), &selected(after), entry, window)
                .map_err(|error| anyhow::anyhow!("switch config delta: {error:?}"))
        })
        .collect()
}

async fn wait_until_idle(coordinator: &EmbeddingSwitchCoordinator) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = coordinator
                .status()
                .await
                .map_err(|error| anyhow::anyhow!("switch status: {error:?}"))?;
            if status.status != "running" {
                anyhow::ensure!(
                    status.status == "not_found",
                    "switch did not settle: {status:?}"
                );
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

fn observe_native(
    case: &Case,
    corpus: &Path,
    manifest: &Value,
    window: &Window,
    python_partial: bool,
) -> anyhow::Result<Observation> {
    let spec = case.request.as_ref().context("recorded switch request")?;
    let recording: Value =
        serde_json::from_slice(&std::fs::read(corpus.join(format!("{}.json", case.name)))?)?;
    let credential = recording["credential"]
        .as_str()
        .context("recorded credential")?;
    let group_name = if recording["daemon"] == "own" {
        case.name.as_str()
    } else {
        recording["group"].as_str().unwrap_or_default()
    };
    let group = &manifest["groups"]["catalog_ai"][group_name];
    let seeds = recording["seed"].as_array().map_or(&[][..], Vec::as_slice);
    let crash = !python_partial
        && seeds
            .iter()
            .any(|seed| seed.get("restart_daemon").is_some());
    let database = ready_database().context("switch replay requires the isolated test hub")?;
    let mut connection = connect_readwrite_without_grant(database.url())?;
    let home = tempfile::tempdir()?;
    let deployment_token = gobby_core::grant::deployment_token(home.path());
    if matches!(
        case.name.as_str(),
        "catalog_ai_switch_resume_gc_legacy_alias"
            | "catalog_ai_switch_resume_gc_generation_ack"
            | "catalog_ai_switch_start_crash_complete_before_active"
    ) {
        // Python increments the locked config revision when it commits a generation.
        // The completion and acknowledgement seeds must see that positive revision.
        let updated = connection.execute(
            "UPDATE config_state SET revision = revision + 1 WHERE id AND revision = 0",
            &[],
        )?;
        anyhow::ensure!(updated == 1, "expected fresh switch fixture config state");
    }
    let live = seed_database(
        &mut connection,
        corpus,
        &recording,
        group,
        &deployment_token,
    )?;
    if case.name == "catalog_ai_switch_start_crash_complete_before_active" {
        apply_seed(&mut connection, corpus, "catalog_ai_switch_resume_gc.sql")?;
    }
    if case.name == "catalog_ai_switch_abort_already_flipping" {
        connection.execute("UPDATE config_store SET value = jsonb_set(value::jsonb, '{target_api_base}', to_jsonb($1::text))::text WHERE key = $2", &[&format!("{PROVIDER_URL}/v1"), &JOURNAL])?;
    }
    let mut before = config_rows(&mut connection)?;
    write_capability_signing_key(home.path(), &SIGNING_KEY)?;
    let operator_key = api_key_format::encode(&[7; 32]);
    let pool = replay_pool(database.url())?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let mut vectors = VectorStore::seed(group)?;
    if python_partial {
        let journal = config_value(&before, JOURNAL)?.context("Python partial-state journal")?;
        let target = journal["physical_names"]["memories"]
            .as_str()
            .context("memory alias target")?;
        anyhow::ensure!(
            vectors.collections.remove("memories").is_some()
                && vectors.collections.contains_key(target),
            "invalid Python partial-state topology"
        );
        vectors
            .aliases
            .insert("memories".to_owned(), target.to_owned());
    }
    let vectors = Arc::new(Mutex::new(vectors));
    let provider = Arc::new(FixtureProvider::new(group, None));
    let graph = if group["engines"]["graph"] == true {
        let active_dim = group["config"]["ai.embeddings.dim"]
            .as_u64()
            .context("graph fixture active dimension")?;
        let journal = config_value(&before, JOURNAL)?.context("graph fixture switch journal")?;
        let target_dim = journal["target_dim"]
            .as_u64()
            .context("graph fixture target dimension")?;
        let target_model = journal["target_model"]
            .as_str()
            .context("graph fixture target model")?;
        anyhow::ensure!(
            active_dim != target_dim,
            "graph fixture needs an index transition"
        );
        Some(Arc::new(PromotedGraphProjection(Mutex::new(
            PromotedGraph::new(
                usize::try_from(active_dim)?,
                target_model.to_owned(),
                usize::try_from(target_dim)?,
            ),
        ))))
    } else {
        None
    };
    let response = runtime.block_on(async {
        if spec["method"] == "GET" {
            let secrets = Arc::new(SecretStore::new(pool.clone(), home.path().to_path_buf()));
            let mut extensions = Extensions::new();
            extensions.insert(EmbeddingSwitchCoordinator::new(pool.clone(), secrets, Arc::new(StatusOnlyRunner)));
            let door = native_door(home.path(), pool, extensions, &operator_key, live)?;
            return send(&door, request(spec, credential, &operator_key)?).await;
        }
        let listener = vector_listener().await?;
        let endpoint = listener.local_addr()?;
        let gate: CrashGate = Default::default();
        let router = vector_router(Arc::clone(&vectors)).layer(middleware::from_fn_with_state(gate.clone(), vector_boundary));
        tokio::spawn(async move { axum::serve(listener, router).await.expect("fixture vector server"); });
        if crash {
            let crash_vectors = CrashVectors { endpoint, gate: &gate, store: &vectors };
            before = run_crash_seed(case, group, seeds, home.path(), &database, crash_vectors, &mut connection).await?;
            tokio::task::block_in_place(|| connection.execute(
                "UPDATE config_active_state SET revision = config_state.revision FROM config_state WHERE config_state.id AND deployment_token = $1",
                &[&deployment_token],
            ))?;
        }
        let memory: Arc<dyn CollectionRebuildSeam> = match graph.as_ref() {
            Some(graph) => graph.clone(),
            None => Arc::new(EmptyProjection),
        };
        let (door, coordinator) = mutation_door(home.path(), pool, provider.clone(), endpoint, &operator_key, memory)?;
        let mut abort_hold = None;
        if !crash && !python_partial && let Some(seed) = seeds.iter().find_map(|seed| seed.get("http")) {
            let hold = Arc::new(Boundary { method: Method::GET, path: "/aliases".into(), after: false, reached: Notify::new(), release: Notify::new() });
            *gate.lock().unwrap() = Some(hold.clone());
            let prior = setup_request(seed);
            let initiated = send(&door, request(&prior, "operator", &operator_key)?).await?;
            anyhow::ensure!(initiated["status"] == 200, "switch setup request failed: {initiated}");
            tokio::time::timeout(LIMIT, hold.reached.notified()).await.context("waiting for the flipping abort fixture")?;
            abort_hold = Some(hold);
        }
        let response = send(&door, request(spec, credential, &operator_key)?).await;
        if let Some(hold) = abort_hold {
            hold.release.notify_one();
        }
        let response = response?;
        if case.side_effects.iter().any(|effect| effect["channel"] == "qdrant_state") {
            wait_until_idle(&coordinator).await?;
        }
        if group_name == "llm_switch_single" {
            tokio::time::timeout(LIMIT, async {
                while !provider.0.lock().unwrap().calls.iter().any(|call| call["body"]["input"] == json!(["x"])) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.context("waiting for the worker's held dimension probe")?;
        }
        Ok::<_, anyhow::Error>(response)
    })?;
    let after = config_rows(&mut connection)?;
    if case
        .side_effects
        .iter()
        .any(|effect| effect["channel"] == "qdrant_state")
    {
        verify_completed(&after, &vectors.lock().unwrap(), &response)?;
    }
    let db_delta = config_delta(case, &before, &after, window)?;
    let trace = provider.0.lock().unwrap();
    let provider_calls = if case.name == "catalog_ai_switch_start_lmstudio_loaded_model" {
        // This row records target resolution and the accepted start, before the
        // background staging worker begins its own provider setup.
        let probe_index = trace
            .calls
            .iter()
            .position(|call| {
                call["method"] == "POST"
                    && call["path"] == "/v1/embeddings"
                    && call["body"]["input"] == json!(["dim probe"])
            })
            .context("LM Studio start did not probe the loaded model")?;
        let probe = &trace.calls[probe_index];
        let journal =
            config_value(&after, JOURNAL)?.context("LM Studio start did not acquire its lease")?;
        anyhow::ensure!(
            journal["run_id"] == response["body"]["run_id"]
                && journal["target_model"] == probe["body"]["model"],
            "LM Studio lease does not name the run and model selected by start"
        );
        anyhow::ensure!(
            trace.commands.is_empty(),
            "native LM Studio start ran a CLI command"
        );
        &trace.calls[..=probe_index]
    } else {
        trace.calls.as_slice()
    };
    let side_effects = case
        .side_effects
        .iter()
        .map(|entry| match entry["channel"].as_str() {
            Some("qdrant_state") => {
                let mut snapshot = vectors.lock().unwrap().snapshot();
                if let Some(graph) = &graph {
                    snapshot["graph"] = graph.0.lock().unwrap().snapshot()?;
                }
                Ok(json!([snapshot]))
            }
            Some("provider_loopback") => Ok(json!(provider_calls)),
            Some("stub_calls") => Ok(json!(trace.commands)),
            _ => anyhow::bail!("unexpected switch capture channel"),
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(Observation {
        response,
        db_delta,
        side_effects,
    })
}

fn normalize_vllm_model_list_content_type(calls: &mut Value) {
    if let Some(calls) = calls.as_array_mut() {
        for call in calls {
            if call["method"] == "GET"
                && call["path"] == "/v1/models"
                && call.get("body").is_some_and(Value::is_null)
                && let Some(content_type) = call.get_mut("content_type")
            {
                *content_type = Value::Null;
            }
        }
    }
}

fn with_ruled_response(case: &Case, observed: &mut Observation) -> Case {
    let mut adapted = case.clone();
    let category = match case.name.as_str() {
        "catalog_ai_switch_start_vllm_missing_model" => Some("InvalidModel"),
        "catalog_ai_switch_start_vllm_multiple_models" => Some("MultipleLoadedModels"),
        "catalog_ai_switch_start_vllm_dimension_mismatch" => Some("DimensionMismatch"),
        _ => None,
    };
    if let Some(category) = category {
        // Exact sanitized category per coordinator ruling 0299366d.
        adapted.response.as_mut().expect("v3 response")["body"]["detail"] = json!(category);
        adapted.normalizers.remove("/response/body/detail");
    }
    if category.is_some() || case.name == "catalog_ai_switch_start_vllm_detect_and_start" {
        for (effect, actual) in adapted
            .side_effects
            .iter_mut()
            .zip(&mut observed.side_effects)
        {
            if effect["channel"] == "provider_loopback" {
                normalize_vllm_model_list_content_type(&mut effect["recorded"]);
                normalize_vllm_model_list_content_type(actual);
            }
        }
    }
    if case.name == "catalog_ai_switch_start_lmstudio_loaded_model" {
        // Native resolves the loaded instance through the HTTP model API. Python's lms
        // stub is the sole discarded channel; observe_native still proves the real lease.
        let stub = adapted
            .side_effects
            .iter()
            .position(|effect| effect["channel"] == "stub_calls")
            .expect("recorded LM Studio CLI channel");
        adapted.side_effects.remove(stub);
        observed.side_effects.remove(stub);
    }
    if matches!(
        case.name.as_str(),
        "catalog_ai_switch_start_crash_complete_before_active"
            | "catalog_ai_switch_start_crash_gc_delete"
    ) {
        // F2 keeps a same-run GC journal until collection deletion finishes. The recorder
        // returned not_found with no journal and left the retired collections in place.
        adapted.response.as_mut().expect("v3 response")["body"] = json!({
            "run_id": "1024-cafe4080", "status": "resumed", "message": "Embedding switch resumed"
        });
        adapted.db_delta[0]["recorded"]["removed"] = json!([{"key": JOURNAL, "value": "@denied@"}]);
        let retained = ["memories@1024-cafe4080", "tool_embeddings@1024-cafe4080"];
        adapted.side_effects[0]["recorded"][0]["collections"]
            .as_array_mut()
            .expect("recorded collection inventory")
            .retain(|collection| {
                collection["name"]
                    .as_str()
                    .is_some_and(|name| retained.contains(&name))
            });
    }
    adapted
}

#[test]
fn recorded_switch_rows_match_or_have_a_ruled_disposition() {
    if std::env::var_os(CHILD_RECIPE).is_some() {
        switch_replay_crash_child().expect("switch replay crash child");
        return;
    }
    let manifest_path = v3_manifest();
    let corpus = manifest_path.parent().expect("v3 case directory");
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).expect("read v3 manifest"))
            .expect("parse v3 fixture groups");
    let cases = load_manifest(&manifest_path).expect("load the v3 corpus");
    let cases: Vec<_> = cases
        .iter()
        .filter(|case| {
            case.name.starts_with("catalog_ai_switch_")
                || case
                    .name
                    .starts_with("callers_get_embeddings_switch_status_")
        })
        .collect();
    let mut rows = BTreeMap::new();
    for case in &cases {
        let row = case.ledger_key.as_deref().expect("a v3 switch ledger row");
        *rows.entry(row).or_insert(0) += 1;
    }
    assert_eq!(
        rows,
        BTreeMap::from([
            ("HTTP GET /api/embeddings/switch/status", 6),
            ("HTTP POST /api/embeddings/switch/abort", 2),
            ("HTTP POST /api/embeddings/switch/resume", 13),
            ("HTTP POST /api/embeddings/switch/start", 10),
        ])
    );

    let window = open_window();
    let waivers = no_waivers();
    let mut differences = Vec::new();
    for case in cases {
        let mut observed = match observe_native(case, corpus, &manifest, &window, false) {
            Ok(observed) => observed,
            Err(error) => {
                differences.push(format!("{}: {error:#}", case.name));
                continue;
            }
        };
        if case.name == "catalog_ai_switch_start_crash_flip_after_memory_alias" {
            match observe_native(case, corpus, &manifest, &window, true) {
                Ok(partial)
                    if partial.response == observed.response
                        && partial.db_delta == observed.db_delta
                        && partial.side_effects == observed.side_effects => {}
                paired => differences.push(format!(
                    "{}: atomic and Python partial-state observations differ: {paired:?}",
                    case.name
                )),
            }
        }
        match classify(
            &with_ruled_response(case, &mut observed),
            &waivers,
            &observed,
            &window,
        ) {
            Ok(Replay::Match) => {}
            outcome => differences.push(format!("{}: {outcome:?}", case.name)),
        }
    }
    assert!(
        differences.is_empty(),
        "embedding switch replay differences ({}):\n{}",
        differences.len(),
        differences.join("\n")
    );
}
