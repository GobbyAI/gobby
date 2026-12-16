use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    pin::Pin,
    process::{Child, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use gobby_ai::{
    config::EmbeddingBinding,
    host::{AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError},
    switch::{
        NativeSwitchRunner,
        coordinator::{EmbeddingSwitchCoordinator, SwitchOperationStatus},
    },
};
use gobby_core::{
    config::{EmbeddingConfig, QdrantConfig},
    embedding_generation::{
        CollectionRebuildSeam, CompletedSwitchRecord, EmbeddingGenerationError,
        EmbeddingGenerationSnapshot, EmbeddingGenerationState, ProjectionSourceKind, SwitchJournal,
        SwitchPhase,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    qdrant::{self, AliasAction, VectorCollectionSchema},
    route_family::BoxFut,
    schema::SchemaRunner,
};
use gobby_runtime::{embedding_switch::EmbeddingSwitchJournal, secrets::SecretStore};
use gobby_test_support::{
    database::{RunDatabase, start_run_database},
    hub_guard::{DbUrlError, check_test_hub, database_url_for_tests},
};

const RUN: &str = "1024-cafe4080";
const OLD: &str = "768-01234567";
const MODEL: &str = "fixture-embedding";
const BASE: &str = "http://127.0.0.1:9/v1";
const JOURNAL: &str = "ai.embeddings.switch_run";
const COMPLETED: &str = "ai.embeddings.completed_switch";
const WATCHDOG: Duration = Duration::from_secs(10);

struct TestDb {
    pool: Arc<Pool>,
    secrets: Arc<SecretStore>,
    _home: tempfile::TempDir,
    _run: RunDatabase,
}

impl TestDb {
    fn new() -> Option<Self> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => return None,
            Err(error) => panic!("{error}"),
        };
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("isolated test hub");
        let run = start_run_database(&guard).expect("isolated switch build database");
        let mut client = connect_readwrite_without_grant(run.url()).expect("connect to test DB");
        SchemaRunner::new(&mut client, "public")
            .and_then(|runner| {
                runner
                    .with_catalog_lock_wait(
                        SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                        SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                    )
                    .apply()
            })
            .expect("apply test schema");
        let pool = Arc::new(
            Pool::build(
                run.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-test-switch-build".into(),
                    acquire_timeout: WATCHDOG,
                },
            )
            .expect("isolated pool"),
        );
        let home = tempfile::tempdir().expect("isolated secret store directory");
        let secrets = Arc::new(SecretStore::new(pool.clone(), home.path().to_path_buf()));
        Some(Self {
            pool,
            secrets,
            _home: home,
            _run: run,
        })
    }

    async fn seed(&self, journal: &SwitchJournal) {
        let revision = EmbeddingGenerationSnapshot::read(&self.pool)
            .await
            .unwrap()
            .revision;
        EmbeddingSwitchJournal::new(&self.pool, &self.secrets)
            .compare_and_set_switch_journal(revision, None, Some(journal))
            .await
            .expect("seed the persisted run through the journal writer");
    }
}

/// Reuse the REC-CATALOG pinned, disposable container fixture. Its stdin lifetime
/// controls cleanup; the endpoint can never be inherited from the user's config.
struct DisposableQdrant {
    child: Child,
    stdout: BufReader<ChildStdout>,
    config: QdrantConfig,
}

impl DisposableQdrant {
    fn new() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut child = Command::new("uv")
            .args([
                "run",
                "--no-sync",
                "python",
                "-c",
                r#"
import json
import os
import sys
from threading import Lock
from urllib.parse import quote, unquote, urlsplit

import httpx

from tests.contracts.catalog.fakes.qdrant import QdrantContainer, HoldableProxy, docker_precondition


class TrackingProxy(HoldableProxy):
    def __init__(self, upstream):
        super().__init__(upstream)
        self.collection_creates = set()
        self.alias_creates = set()
        self.names_lock = Lock()

    def _forward(self, method, target, headers, body):
        parts = urlsplit(target).path.split("/")
        # Record before forwarding in case Qdrant applies a request whose response is lost.
        with self.names_lock:
            if method == "PUT" and len(parts) == 3 and parts[1] == "collections":
                self.collection_creates.add(unquote(parts[2]))
            if method == "POST" and parts == ["", "collections", "aliases"]:
                for action in json.loads(body)["actions"]:
                    if "create_alias" in action:
                        self.alias_creates.add(action["create_alias"]["alias_name"])
        return super()._forward(method, target, headers, body)


def result(client, method, path, **kwargs):
    response = client.request(method, path, **kwargs)
    response.raise_for_status()
    return response.json()["result"]


def inventory(client):
    collections = {row["name"] for row in result(client, "GET", "/collections")["collections"]}
    aliases = {row["alias_name"] for row in result(client, "GET", "/aliases")["aliases"]}
    return collections, aliases


def require_empty(client):
    collections, aliases = inventory(client)
    if collections or aliases:
        raise RuntimeError(
            f"reserved Qdrant test service is not empty: {sorted(collections)=}, {sorted(aliases)=}"
        )


def cleanup(client, proxy):
    collections, aliases = inventory(client)
    if aliases - proxy.alias_creates:
        raise RuntimeError("unexpected alias on reserved Qdrant test service; cleanup stopped")
    if aliases:
        result(
            client, "POST", "/collections/aliases",
            json={"actions": [{"delete_alias": {"alias_name": name}} for name in sorted(aliases)]},
        )
    for name in sorted(collections & proxy.collection_creates):
        result(client, "DELETE", f"/collections/{quote(name, safe='')}")
    require_empty(client)


def serve(proxy):
    print(proxy.base_url, flush=True)
    for line in sys.stdin:
        if line.strip() != "trace":
            raise ValueError("unknown fixture command")
        print(json.dumps(proxy.forwarded()), flush=True)


external = os.environ.get("GOBBY_SWITCH_TEST_QDRANT_URL")
if external is None:
    precondition = docker_precondition()
    if not precondition.available:
        raise RuntimeError(precondition.reason)
    with QdrantContainer(run_token=sys.argv[1]) as fixture:
        with HoldableProxy(fixture.url) as proxy:
            serve(proxy)
else:
    if external != "http://127.0.0.1:26333":
        raise RuntimeError("expected the reserved loopback Qdrant test service on port 26333")
    with httpx.Client(base_url=external, trust_env=False, timeout=10.0) as client:
        require_empty(client)
        proxy = TrackingProxy(external)
        try:
            with proxy:
                serve(proxy)
        finally:
            cleanup(client, proxy)
"#,
            ])
            .arg(uuid::Uuid::new_v4().simple().to_string())
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("launch disposable Qdrant fixture");
        let mut stdout = BufReader::new(child.stdout.take().expect("fixture stdout"));
        let mut endpoint = String::new();
        stdout
            .read_line(&mut endpoint)
            .expect("read disposable endpoint");
        let endpoint = endpoint.trim();
        let port = endpoint
            .strip_prefix("http://127.0.0.1:")
            .and_then(|port| port.parse::<u16>().ok());
        if !port.is_some_and(|port| {
            ![0, 6333, 6334, 26333].contains(&port)
                && !gobby_test_support::ports::HUB_PORTS.contains(&port)
        }) {
            drop(child.stdin.take());
            let status = child.wait().expect("reap failed fixture");
            panic!("disposable Qdrant fixture did not supply an isolated endpoint: {status}");
        }
        Self {
            child,
            stdout,
            config: QdrantConfig {
                url: Some(endpoint.into()),
                api_key: None,
            },
        }
    }

    fn trace(&mut self) -> Vec<serde_json::Value> {
        let input = self.child.stdin.as_mut().expect("fixture control input");
        writeln!(input, "trace").expect("request forwarded operation trace");
        input.flush().unwrap();
        let mut line = String::new();
        self.stdout
            .read_line(&mut line)
            .expect("read forwarded operation trace");
        serde_json::from_str(&line).expect("fixture trace JSON")
    }

    fn seed(&self, generation: &str, aliases: bool, dim: usize) {
        for kind in ["memories", "tool_embeddings"] {
            let name = format!("{kind}@{generation}");
            qdrant::ensure_collection(
                &self.config,
                &name,
                VectorCollectionSchema {
                    size: dim,
                    distance: "Cosine".into(),
                },
            )
            .unwrap();
            if aliases {
                qdrant::update_aliases(
                    &self.config,
                    &[AliasAction::Create {
                        alias_name: kind,
                        collection_name: &name,
                    }],
                )
                .unwrap();
            }
        }
    }
}

impl Drop for DisposableQdrant {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let failure = match self.child.wait() {
            Ok(status) if status.success() => return,
            Ok(status) => format!("Qdrant fixture cleanup failed: {status}"),
            Err(error) => format!("reap disposable fixture: {error}"),
        };
        if std::thread::panicking() {
            eprintln!("{failure}");
        } else {
            panic!("{failure}");
        }
    }
}

struct NoProvider(Trace);

impl AiHost for NoProvider {
    fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        self.0
            .lock()
            .unwrap()
            .push(Event::Failure("unexpected provider request".into()));
        Box::pin(async { Err(TransportError::Other("unexpected provider request".into())) })
    }
    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        self.0
            .lock()
            .unwrap()
            .push(Event::Failure("unexpected provider command".into()));
        Box::pin(async { Err(CommandError::Other("unexpected provider command".into())) })
    }
    fn which(&self, _name: &str) -> Option<PathBuf> {
        None
    }
    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

#[derive(Default)]
struct StagingProvider {
    calls: AtomicUsize,
    violations: AtomicUsize,
}

impl AiHost for StagingProvider {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, Ordering::Relaxed);
            if request.url != format!("{BASE}/embeddings") || call >= 4 {
                self.violations.fetch_add(1, Ordering::Relaxed);
                return Err(TransportError::Other("unexpected staging request".into()));
            }
            let mut embedding = vec![0.0; 1024];
            embedding[usize::from(call == 3)] = 1.0;
            Ok(HostResponse {
                status: axum::http::StatusCode::OK,
                headers: axum::http::HeaderMap::new(),
                body: serde_json::to_vec(&serde_json::json!({"data":[{"embedding":embedding}]}))
                    .unwrap()
                    .into(),
            })
        })
    }
    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        self.violations.fetch_add(1, Ordering::Relaxed);
        Box::pin(async { Err(CommandError::Other("unexpected provider command".into())) })
    }
    fn which(&self, _name: &str) -> Option<PathBuf> {
        None
    }
    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Event {
    Rebuild(ProjectionSourceKind, String),
    Project(ProjectionSourceKind, String),
    Promote(ProjectionSourceKind),
    Discard(ProjectionSourceKind),
    Failure(String),
}

type Trace = Arc<Mutex<Vec<Event>>>;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Workload {
    Stable,
    Replay,
    Churn,
}

struct FixtureSeam {
    kind: ProjectionSourceKind,
    trace: Trace,
    pool: Arc<Pool>,
    qdrant: QdrantConfig,
    workload: Workload,
}

impl FixtureSeam {
    fn require(&self, condition: bool, message: &str) -> Result<(), EmbeddingGenerationError> {
        if condition {
            Ok(())
        } else {
            self.trace
                .lock()
                .unwrap()
                .push(Event::Failure(message.into()));
            Err(EmbeddingGenerationError::Unavailable)
        }
    }
}

fn assert_fixture_clean(trace: &Trace) {
    let events = trace.lock().unwrap();
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, Event::Failure(..))),
        "fixture failures: {events:?}"
    );
}

async fn project_fixture_point(
    qdrant: QdrantConfig,
    physical: String,
    source_id: String,
    deleted: bool,
) -> Result<(), EmbeddingGenerationError> {
    tokio::task::spawn_blocking(move || {
        if deleted {
            qdrant::delete_points_by_filter(
                &qdrant,
                &physical,
                serde_json::json!({
                    "must": [{"key":"source_id", "match":{"value":source_id}}]
                }),
            )
            .map_err(|_| EmbeddingGenerationError::Unavailable)?;
        } else {
            let mut vector = vec![0.0; 1024];
            vector[0] = 1.0;
            qdrant::upsert(
                &qdrant,
                &physical,
                vec![qdrant::UpsertRequest {
                    id: "cafe4080-0000-4000-8000-000000000001".into(),
                    vector,
                    payload: [("source_id".into(), serde_json::Value::String(source_id))]
                        .into_iter()
                        .collect(),
                }],
            )
            .map_err(|_| EmbeddingGenerationError::Unavailable)?;
        }
        Ok(())
    })
    .await
    .map_err(|_| EmbeddingGenerationError::Unavailable)?
}

async fn append_changes(pool: &Arc<Pool>) -> Result<(), EmbeddingGenerationError> {
    let state = EmbeddingGenerationState::new(pool.clone());
    pool.transaction(None, async |tx| {
        state
            .append_change(tx, ProjectionSourceKind::Memory, "repeated", false)
            .await?;
        state
            .append_change(tx, ProjectionSourceKind::Memory, "repeated", true)
            .await?;
        state
            .append_change(tx, ProjectionSourceKind::Tool, "tool", false)
            .await?;
        Ok(())
    })
    .await
}

async fn append_churn(pool: &Arc<Pool>) -> Result<i64, EmbeddingGenerationError> {
    let state = EmbeddingGenerationState::new(pool.clone());
    pool.transaction(None, async |tx| {
        state
            .append_change(tx, ProjectionSourceKind::Memory, "churn", false)
            .await
    })
    .await
}

impl CollectionRebuildSeam for FixtureSeam {
    fn rebuild<'a>(
        &'a self,
        name: &'a str,
        config: &'a EmbeddingConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), EmbeddingGenerationError>> + Send + 'a>> {
        Box::pin(async move {
            self.require(config.model == MODEL, "rebuild target model")?;
            self.require(config.api_base == BASE, "rebuild target API base")?;
            let snapshot = EmbeddingGenerationSnapshot::read(&self.pool).await?;
            let row = snapshot.rows.iter().find(|row| row.key == JOURNAL);
            self.require(row.is_some(), "published journal")?;
            let journal =
                row.and_then(|row| serde_json::from_value::<SwitchJournal>(row.value.clone()).ok());
            self.require(journal.is_some(), "typed published journal")?;
            let journal = journal.ok_or(EmbeddingGenerationError::InvalidSwitchJournal)?;
            self.require(
                journal.physical_names.len() == 2,
                "both physical names published",
            )?;
            self.require(
                journal
                    .physical_names
                    .values()
                    .any(|physical| physical == name),
                "rebuild target published",
            )?;
            self.trace
                .lock()
                .unwrap()
                .push(Event::Rebuild(self.kind, name.into()));
            if self.workload == Workload::Replay {
                // The rebuild sees the source before its subsequent tombstone.
                let projected = project_fixture_point(
                    self.qdrant.clone(),
                    name.into(),
                    "repeated".into(),
                    false,
                )
                .await;
                self.require(projected.is_ok(), "fixture rebuild projection")?;
                append_changes(&self.pool).await?;
            }
            if self.workload == Workload::Churn {
                append_churn(&self.pool).await?;
            }
            Ok(())
        })
    }

    fn project_change<'a>(
        &'a self,
        source_id: &'a str,
        name: &'a str,
        _config: &'a EmbeddingConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), EmbeddingGenerationError>> + Send + 'a>> {
        Box::pin(async move {
            self.trace
                .lock()
                .unwrap()
                .push(Event::Project(self.kind, source_id.into()));
            // A fixture's authoritative reread, independent of any stale ledger entry.
            if source_id == "repeated" || source_id == "tool" {
                let projected = project_fixture_point(
                    self.qdrant.clone(),
                    name.into(),
                    source_id.into(),
                    source_id == "repeated",
                )
                .await;
                self.require(projected.is_ok(), "fixture change projection")?;
            }
            if self.workload == Workload::Churn {
                append_churn(&self.pool).await?;
            }
            Ok(())
        })
    }

    fn promote<'a>(
        &'a self,
        _config: &'a EmbeddingConfig,
    ) -> Pin<Box<dyn Future<Output = Result<(), EmbeddingGenerationError>> + Send + 'a>> {
        Box::pin(async move {
            let qdrant = self.qdrant.clone();
            let aliases = tokio::task::spawn_blocking(move || qdrant::list_aliases(&qdrant)).await;
            let aliases = aliases.ok().and_then(Result::ok);
            self.require(aliases.is_some(), "read fixture aliases")?;
            let aliases = aliases.ok_or(EmbeddingGenerationError::Unavailable)?;
            for (key, value) in names(RUN) {
                self.require(
                    aliases.get(&key) == Some(&value),
                    "aliases must already be promoted",
                )?;
            }
            let snapshot = EmbeddingGenerationSnapshot::read(&self.pool).await?;
            self.require(
                snapshot.rows.iter().all(|row| row.key != COMPLETED),
                "promotion precedes the durable SQL flip",
            )?;
            self.trace.lock().unwrap().push(Event::Promote(self.kind));
            Ok(())
        })
    }

    fn discard(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<(), EmbeddingGenerationError>> + Send + '_>> {
        Box::pin(async move {
            self.trace.lock().unwrap().push(Event::Discard(self.kind));
            Ok(())
        })
    }
}

fn names(generation: &str) -> BTreeMap<String, String> {
    ["memories", "tool_embeddings"]
        .into_iter()
        .map(|kind| (kind.into(), format!("{kind}@{generation}")))
        .collect()
}

fn journal(phase: SwitchPhase) -> SwitchJournal {
    SwitchJournal {
        run_id: RUN.into(),
        catalog_key: "qwen3-0.6b-q8".into(),
        target_dim: 1024,
        target_model: MODEL.into(),
        target_query_prefix: Some("fixture query: ".into()),
        target_api_base: Some(BASE.into()),
        provider: "vllm".into(),
        phase,
        started_at: "2026-01-01T00:00:00+00:00".into(),
        updated_at: "2026-01-01T00:00:00+00:00".into(),
        old_catalog_id: None,
        old_dim: Some(768),
        old_physical_names: BTreeMap::new(),
        physical_names: BTreeMap::new(),
        caught_up_watermark: 0,
        error: None,
    }
}

fn binding() -> EmbeddingBinding {
    EmbeddingBinding {
        model: "fixture-active".into(),
        api_base: Some(BASE.into()),
        api_key: None,
        dim: 768,
        query_prefix: None,
    }
}

fn coordinator(
    db: &TestDb,
    qdrant: &DisposableQdrant,
    trace: Trace,
    workload: Workload,
) -> EmbeddingSwitchCoordinator {
    coordinator_with_host(
        db,
        qdrant,
        trace.clone(),
        workload,
        Arc::new(NoProvider(trace)),
    )
}

fn coordinator_with_host(
    db: &TestDb,
    qdrant: &DisposableQdrant,
    trace: Trace,
    workload: Workload,
    host: Arc<dyn AiHost>,
) -> EmbeddingSwitchCoordinator {
    let memory = Arc::new(FixtureSeam {
        kind: ProjectionSourceKind::Memory,
        trace: trace.clone(),
        pool: db.pool.clone(),
        qdrant: qdrant.config.clone(),
        workload,
    });
    let tools = Arc::new(FixtureSeam {
        kind: ProjectionSourceKind::Tool,
        trace,
        pool: db.pool.clone(),
        qdrant: qdrant.config.clone(),
        workload: Workload::Stable,
    });
    let runner = NativeSwitchRunner::new(
        db.pool.clone(),
        db.secrets.clone(),
        host,
        qdrant.config.clone(),
        memory,
        tools,
    );
    EmbeddingSwitchCoordinator::new(db.pool.clone(), db.secrets.clone(), Arc::new(runner))
}

async fn resume(
    db: &TestDb,
    coordinator: &EmbeddingSwitchCoordinator,
    binding: Option<EmbeddingBinding>,
) -> CompletedSwitchRecord {
    assert_eq!(coordinator.resume(binding).await.unwrap().status, "resumed");
    completed(db, coordinator).await
}

async fn completed(db: &TestDb, coordinator: &EmbeddingSwitchCoordinator) -> CompletedSwitchRecord {
    let status = settled(coordinator).await;
    assert_eq!(
        status.status, "not_found",
        "completed cleanup leaves no journal: {status:?}"
    );
    let snapshot = EmbeddingGenerationSnapshot::read(&db.pool).await.unwrap();
    let row = snapshot
        .rows
        .into_iter()
        .find(|row| row.key == COMPLETED)
        .expect("completion proof");
    serde_json::from_value(row.value).expect("typed completion")
}

async fn settled(coordinator: &EmbeddingSwitchCoordinator) -> SwitchOperationStatus {
    tokio::time::timeout(WATCHDOG, async {
        loop {
            let status = coordinator.status().await.unwrap();
            if status.status != "running" {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("switch settles")
}

#[test]
fn build_publishes_names_before_watermark() {
    let Some(db) = TestDb::new() else { return };
    let qdrant = DisposableQdrant::new();
    qdrant.seed(OLD, true, 768);
    let trace = Trace::default();
    let coordinator = coordinator(&db, &qdrant, trace.clone(), Workload::Stable);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        db.seed(&journal(SwitchPhase::Building)).await;
        let (locked, held) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let pool = db.pool.clone();
        let mutation = tokio::spawn(async move {
            let state = EmbeddingGenerationState::new(pool.clone());
            pool.transaction(None, async move |tx| {
                state
                    .append_change(
                        tx,
                        ProjectionSourceKind::Memory,
                        "during-publication",
                        false,
                    )
                    .await?;
                locked
                    .send(())
                    .expect("test observes held ledger transaction");
                released.await.expect("test releases ledger transaction");
                state
                    .append_change(tx, ProjectionSourceKind::Memory, "during-publication", true)
                    .await
            })
            .await
        });
        held.await.expect("first ledger row holds the shared lock");
        assert_eq!(
            coordinator.resume(Some(binding())).await.unwrap().status,
            "resumed"
        );
        let published = tokio::time::timeout(WATCHDOG, async {
            loop {
                let snapshot = EmbeddingGenerationSnapshot::read(&db.pool).await.unwrap();
                let row = snapshot
                    .rows
                    .iter()
                    .find(|row| row.key == JOURNAL)
                    .expect("persisted journal");
                let stored: SwitchJournal = serde_json::from_value(row.value.clone()).unwrap();
                if !stored.physical_names.is_empty()
                    || coordinator.status().await.unwrap().status != "running"
                {
                    break stored.physical_names;
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        let trace_before_release = trace.lock().unwrap().clone();
        release
            .send(())
            .expect("complete the ordinary source change");
        let watermark = mutation.await.unwrap().expect("ledger changes committed");
        assert_eq!(
            published.expect("names published while the watermark is blocked"),
            names(RUN)
        );
        assert!(
            trace_before_release.is_empty(),
            "no rebuild before the protected watermark"
        );
        let proof = completed(&db, &coordinator).await;
        assert_fixture_clean(&trace);
        assert_eq!(proof.caught_up_watermark, watermark);
        assert!(
            trace
                .lock()
                .unwrap()
                .iter()
                .all(|event| !matches!(event, Event::Project(..))),
            "initial rebuild subsumes both pre-watermark changes"
        );
    });
}

#[test]
fn build_and_replay_match_python() {
    let Some(db) = TestDb::new() else { return };
    let qdrant = DisposableQdrant::new();
    qdrant.seed(OLD, true, 768);
    qdrant.seed(RUN, false, 768); // an incomplete prior build has the wrong schema
    let trace = Trace::default();
    let coordinator = coordinator(&db, &qdrant, trace.clone(), Workload::Replay);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let proof = runtime.block_on(async {
        db.seed(&journal(SwitchPhase::Building)).await;
        resume(&db, &coordinator, Some(binding())).await
    });
    assert_fixture_clean(&trace);
    assert_eq!(proof.physical_names, names(RUN));
    assert_eq!(proof.old_physical_names, names(OLD));
    assert_eq!(proof.caught_up_watermark, 3);
    let events = trace.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(
                |event| **event == Event::Project(ProjectionSourceKind::Memory, "repeated".into())
            )
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| **event == Event::Project(ProjectionSourceKind::Tool, "tool".into()))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::Rebuild(..)))
            .count(),
        2
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Event::Promote(..)))
            .count(),
        2
    );
    assert_eq!(qdrant::list_aliases(&qdrant.config).unwrap(), names(RUN));
    for physical in names(RUN).values() {
        assert_eq!(
            qdrant::collection_schema(&qdrant.config, physical)
                .unwrap()
                .unwrap()
                .size,
            Some(1024)
        );
    }
    assert_eq!(
        qdrant::collection_point_count(&qdrant.config, &names(RUN)["memories"]).unwrap(),
        Some(0)
    );
    assert_eq!(
        qdrant::collection_point_count(&qdrant.config, &names(RUN)["tool_embeddings"]).unwrap(),
        Some(1)
    );
}

#[test]
fn build_replay_stops_after_twenty_passes() {
    let Some(db) = TestDb::new() else { return };
    let qdrant = DisposableQdrant::new();
    qdrant.seed(OLD, true, 768);
    let trace = Trace::default();
    let coordinator = coordinator(&db, &qdrant, trace.clone(), Workload::Churn);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        db.seed(&journal(SwitchPhase::Building)).await;
        assert_eq!(
            coordinator.resume(Some(binding())).await.unwrap().status,
            "resumed"
        );
        let status = settled(&coordinator).await;
        assert_fixture_clean(&trace);
        let events = trace.lock().unwrap().clone();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, Event::Project(..)))
                .count(),
            20
        );
        assert!(
            events
                .iter()
                .all(|event| !matches!(event, Event::Promote(..)))
        );
        assert_eq!(status.status, "building");
        assert!(status.message.contains("last error:"));
        let snapshot = EmbeddingGenerationSnapshot::read(&db.pool).await.unwrap();
        assert!(snapshot.rows.iter().all(|row| row.key != COMPLETED));
    });
    assert_eq!(qdrant::list_aliases(&qdrant.config).unwrap(), names(OLD));
}

#[test]
fn empty_ack_set_allows_safe_gc() {
    let Some(db) = TestDb::new() else { return };
    let qdrant = DisposableQdrant::new();
    qdrant.seed(OLD, true, 768);
    let trace = Trace::default();
    let coordinator = coordinator(&db, &qdrant, trace.clone(), Workload::Stable);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let proof = runtime.block_on(async {
        db.seed(&journal(SwitchPhase::Building)).await;
        resume(&db, &coordinator, Some(binding())).await
    });
    assert_fixture_clean(&trace);
    assert_eq!(proof.run_id, RUN);
    assert_eq!(qdrant::list_aliases(&qdrant.config).unwrap(), names(RUN));
    let mut collections = names(RUN).into_values().collect::<Vec<_>>();
    collections.sort();
    assert_eq!(
        qdrant::list_collections(&qdrant.config).unwrap(),
        collections
    );
}

#[test]
fn flip_resumes_partial_legacy_alias_state() {
    let Some(db) = TestDb::new() else { return };
    let qdrant = DisposableQdrant::new();
    qdrant.seed(RUN, false, 1024);
    qdrant::ensure_collection(
        &qdrant.config,
        "tool_embeddings",
        VectorCollectionSchema {
            size: 768,
            distance: "Cosine".into(),
        },
    )
    .unwrap();
    let physical = names(RUN);
    qdrant::update_aliases(
        &qdrant.config,
        &[AliasAction::Create {
            alias_name: "memories",
            collection_name: &physical["memories"],
        }],
    )
    .unwrap();
    let mut staged = journal(SwitchPhase::Flipping);
    staged.physical_names = physical.clone();
    staged.old_physical_names = ["memories", "tool_embeddings"]
        .into_iter()
        .map(|kind| (kind.into(), kind.into()))
        .collect();
    let trace = Trace::default();
    let coordinator = coordinator(&db, &qdrant, trace.clone(), Workload::Stable);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let proof = runtime.block_on(async {
        db.seed(&staged).await;
        resume(&db, &coordinator, Some(binding())).await
    });
    assert_fixture_clean(&trace);
    assert_eq!(proof.physical_names, physical);
    assert_eq!(qdrant::list_aliases(&qdrant.config).unwrap(), physical);
    let mut collections = physical.into_values().collect::<Vec<_>>();
    collections.sort();
    assert_eq!(
        qdrant::list_collections(&qdrant.config).unwrap(),
        collections
    );
    let events = trace.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.contains(&Event::Promote(ProjectionSourceKind::Memory)));
    assert!(events.contains(&Event::Promote(ProjectionSourceKind::Tool)));
}

#[test]
fn flip_promotes_after_one_alias_commit_before_sql_completion() {
    let Some(db) = TestDb::new() else { return };
    let qdrant = DisposableQdrant::new();
    qdrant.seed(OLD, true, 768);
    qdrant.seed(RUN, false, 1024);
    let physical = names(RUN);
    qdrant::update_aliases(
        &qdrant.config,
        &[
            AliasAction::Delete {
                alias_name: "memories",
            },
            AliasAction::Create {
                alias_name: "memories",
                collection_name: &physical["memories"],
            },
        ],
    )
    .unwrap();
    let mut staged = journal(SwitchPhase::Flipping);
    staged.physical_names = physical.clone();
    staged.old_physical_names = names(OLD);
    let trace = Trace::default();
    let coordinator = coordinator(&db, &qdrant, trace.clone(), Workload::Stable);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let proof = runtime.block_on(async {
        db.seed(&staged).await;
        resume(&db, &coordinator, Some(binding())).await
    });
    assert_fixture_clean(&trace);
    assert_eq!(proof.physical_names, physical);
    assert_eq!(proof.old_physical_names, names(OLD));
    assert_eq!(qdrant::list_aliases(&qdrant.config).unwrap(), physical);
    let events = trace.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.contains(&Event::Promote(ProjectionSourceKind::Memory)));
    assert!(events.contains(&Event::Promote(ProjectionSourceKind::Tool)));
}

#[test]
fn resume_after_completion_crash_finishes_pending_gc() {
    if let Some((resumed, proof)) = resume_post_completion(SwitchPhase::Gc, false) {
        assert_eq!(
            resumed, proof,
            "resuming GC preserves the durable completion"
        );
    }
}

#[test]
fn resume_active_without_binding_finishes_pending_gc() {
    if let Some((resumed, proof)) = resume_post_completion(SwitchPhase::Active, false) {
        assert_eq!(
            resumed, proof,
            "resuming Active preserves the durable completion"
        );
    }
}

#[test]
fn resume_gc_repairs_a_missing_receipt_for_the_current_generation() {
    if let Some((mut resumed, previous)) = resume_post_completion(SwitchPhase::Gc, true) {
        assert!(resumed.committed_revision > previous.committed_revision);
        resumed.committed_revision = previous.committed_revision;
        assert_eq!(resumed, previous);
    }
}

fn resume_post_completion(
    phase: SwitchPhase,
    remove_receipt: bool,
) -> Option<(CompletedSwitchRecord, CompletedSwitchRecord)> {
    let db = TestDb::new()?;
    let qdrant = DisposableQdrant::new();
    qdrant.seed(OLD, false, 768);
    qdrant.seed(RUN, true, 1024);
    let mut staged = journal(SwitchPhase::Flipping);
    staged.physical_names = names(RUN);
    staged.old_physical_names = names(OLD);
    let trace = Trace::default();
    let coordinator = coordinator(&db, &qdrant, trace.clone(), Workload::Stable);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let proof = runtime.block_on(async {
        db.seed(&staged).await;
        let revision = EmbeddingGenerationSnapshot::read(&db.pool)
            .await
            .unwrap()
            .revision;
        EmbeddingSwitchJournal::new(&db.pool, &db.secrets)
            .complete_embedding_switch(revision, &staged)
            .await
            .unwrap()
    });
    // Reproduce an ordinary interrupted cleanup: one retired collection was
    // already removed after the completion transaction, the second remains.
    qdrant::delete_collection(&qdrant.config, &staged.old_physical_names["memories"]).unwrap();
    if remove_receipt {
        runtime.block_on(async {
            db.pool
                .transaction(None, async |transaction| {
                    transaction
                        .execute("DELETE FROM config_store WHERE key = $1", &[&COMPLETED])
                        .await?;
                    Ok::<(), EmbeddingGenerationError>(())
                })
                .await
                .unwrap();
        });
    }
    if phase == SwitchPhase::Active {
        runtime.block_on(async {
            let revision = EmbeddingGenerationSnapshot::read(&db.pool)
                .await
                .unwrap()
                .revision;
            staged.phase = SwitchPhase::Active;
            EmbeddingSwitchJournal::new(&db.pool, &db.secrets)
                .compare_and_set_switch_journal(revision, Some(RUN), Some(&staged))
                .await
                .unwrap();
        });
    }
    let resumed = runtime.block_on(resume(&db, &coordinator, None));
    assert_fixture_clean(&trace);
    assert!(
        trace.lock().unwrap().is_empty(),
        "GC does not rerun build or promotion"
    );
    assert_eq!(qdrant::list_aliases(&qdrant.config).unwrap(), names(RUN));
    let mut collections = names(RUN).into_values().collect::<Vec<_>>();
    collections.sort();
    assert_eq!(
        qdrant::list_collections(&qdrant.config).unwrap(),
        collections
    );
    Some((resumed, proof))
}

#[test]
fn resume_staging_matches_python() {
    if let Some(probes) = resume_matches_python_per_phase(SwitchPhase::Staging) {
        assert_eq!(
            probes, 4,
            "staging performs one dimension and three smoke probes"
        );
    }
}

#[test]
fn resume_building_matches_python() {
    if let Some(probes) = resume_matches_python_per_phase(SwitchPhase::Building) {
        assert_eq!(probes, 0, "building does not repeat staging");
    }
}

#[test]
fn resume_flipping_matches_python() {
    if let Some(probes) = resume_matches_python_per_phase(SwitchPhase::Flipping) {
        assert_eq!(probes, 0, "flipping does not repeat staging");
    }
}

fn resume_matches_python_per_phase(phase: SwitchPhase) -> Option<usize> {
    // The recorder's ordinary legacy flip ends with these aliases and empty
    // target collections. Compare the durable end state directly, not the
    // now-atomic alias request sequence or the ruled native pending-GC phase.
    let baseline: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_switch_resume_legacy_flip.json"
    ))
    .unwrap();
    let state = &baseline["side_effects"][0]["recorded"][0];
    let expected_aliases: BTreeMap<String, String> = state["aliases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|alias| {
            (
                alias["alias_name"].as_str().unwrap().into(),
                alias["collection_name"].as_str().unwrap().into(),
            )
        })
        .collect();
    let expected_points: BTreeMap<String, u64> = state["collections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|collection| {
            (
                collection["name"].as_str().unwrap().into(),
                collection["points_count"].as_u64().unwrap(),
            )
        })
        .collect();
    {
        let db = TestDb::new()?;
        let qdrant = DisposableQdrant::new();
        let mut persisted = journal(phase);
        if phase == SwitchPhase::Flipping {
            qdrant.seed(OLD, false, 768);
            qdrant.seed(RUN, true, 1024);
            persisted.physical_names = names(RUN);
            persisted.old_physical_names = names(OLD);
        } else {
            qdrant.seed(OLD, true, 768);
        }
        let provider = Arc::new(StagingProvider::default());
        let trace = Trace::default();
        let coordinator = coordinator_with_host(
            &db,
            &qdrant,
            trace.clone(),
            Workload::Stable,
            provider.clone(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let proof = runtime.block_on(async {
            db.seed(&persisted).await;
            resume(&db, &coordinator, Some(binding())).await
        });
        assert_fixture_clean(&trace);
        assert_eq!(provider.violations.load(Ordering::Relaxed), 0, "{phase:?}");
        assert_eq!(proof.target_dim, 1024, "{phase:?}");
        assert_eq!(proof.target_model, MODEL, "{phase:?}");
        assert_eq!(
            qdrant::list_aliases(&qdrant.config).unwrap(),
            expected_aliases,
            "{phase:?}"
        );
        let actual_points = qdrant::list_collections(&qdrant.config)
            .unwrap()
            .into_iter()
            .map(|name| {
                let count = qdrant::collection_point_count(&qdrant.config, &name)
                    .unwrap()
                    .unwrap();
                (name, count)
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(actual_points, expected_points, "{phase:?}");
        Some(provider.calls.load(Ordering::Relaxed))
    }
}

#[test]
fn gc_and_abort_cleanup_preserve_live_collections() {
    if let Some(events) = aborted_cleanup(false) {
        assert!(events.contains(&Event::Discard(ProjectionSourceKind::Memory)));
        assert!(events.contains(&Event::Discard(ProjectionSourceKind::Tool)));
    }
}

#[test]
fn resume_aborted_without_binding_preserves_live_collections() {
    if let Some(events) = aborted_cleanup(true) {
        assert!(events.contains(&Event::Discard(ProjectionSourceKind::Memory)));
        assert!(events.contains(&Event::Discard(ProjectionSourceKind::Tool)));
    }
}

fn aborted_cleanup(resume_run: bool) -> Option<Vec<Event>> {
    let db = TestDb::new()?;
    let qdrant = DisposableQdrant::new();
    qdrant.seed(OLD, true, 768);
    qdrant.seed(RUN, false, 1024);
    let mut pending = journal(SwitchPhase::Aborted);
    pending.physical_names = names(RUN);
    let trace = Trace::default();
    let coordinator = coordinator(&db, &qdrant, trace.clone(), Workload::Stable);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        db.seed(&pending).await;
        if resume_run {
            assert_eq!(coordinator.resume(None).await.unwrap().status, "resumed");
        } else {
            assert_eq!(coordinator.abort(None).await.unwrap().status, "aborted");
        }
        assert_eq!(settled(&coordinator).await.status, "not_found");
    });
    assert_fixture_clean(&trace);
    let events = trace.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(qdrant::list_aliases(&qdrant.config).unwrap(), names(OLD));
    let mut collections = names(OLD).into_values().collect::<Vec<_>>();
    collections.sort();
    assert_eq!(
        qdrant::list_collections(&qdrant.config).unwrap(),
        collections
    );
    Some(events.clone())
}

#[test]
fn gc_sweeps_retired_alias_before_collection_and_counts_deletes() {
    let Some(db) = TestDb::new() else { return };
    let mut qdrant = DisposableQdrant::new();
    qdrant.seed(OLD, false, 768);
    qdrant.seed(RUN, true, 1024);
    qdrant::ensure_collection(
        &qdrant.config,
        "gobby_github_issues@retired",
        VectorCollectionSchema {
            size: 768,
            distance: "Cosine".into(),
        },
    )
    .unwrap();
    qdrant::update_aliases(
        &qdrant.config,
        &[AliasAction::Create {
            alias_name: "gobby_github_issues",
            collection_name: "gobby_github_issues@retired",
        }],
    )
    .unwrap();
    let seed_trace_len = qdrant.trace().len();
    let fixture_trace = Trace::default();
    let coordinator = coordinator(&db, &qdrant, fixture_trace.clone(), Workload::Stable);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut staged = journal(SwitchPhase::Flipping);
        staged.physical_names = names(RUN);
        staged.old_physical_names = names(OLD);
        db.seed(&staged).await;
        let revision = EmbeddingGenerationSnapshot::read(&db.pool)
            .await
            .unwrap()
            .revision;
        EmbeddingSwitchJournal::new(&db.pool, &db.secrets)
            .complete_embedding_switch(revision, &staged)
            .await
            .unwrap();
        resume(&db, &coordinator, None).await;
    });
    assert_fixture_clean(&fixture_trace);
    let trace = qdrant.trace();
    let operations = &trace[seed_trace_len..];
    let retired_delete = operations
        .iter()
        .position(|event| {
            event["method"] == "DELETE"
                && event["path"] == "/collections/gobby_github_issues%40retired"
        })
        .expect("retired collection deletion");
    assert!(
        operations[..retired_delete]
            .iter()
            .any(|event| event["method"] == "POST" && event["path"] == "/collections/aliases"),
        "alias update must precede retired collection deletion"
    );
    let deletes = operations
        .iter()
        .filter(|event| event["method"] == "DELETE" && event["status"] == 200)
        .count();
    assert_eq!(
        deletes, 3,
        "two superseded managed collections and one retired collection"
    );
    assert_eq!(qdrant::list_aliases(&qdrant.config).unwrap(), names(RUN));
    let mut collections = names(RUN).into_values().collect::<Vec<_>>();
    collections.sort();
    assert_eq!(
        qdrant::list_collections(&qdrant.config).unwrap(),
        collections
    );
}
