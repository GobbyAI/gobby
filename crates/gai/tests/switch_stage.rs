use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use chrono::{DateTime, Utc};
use gobby_ai::config::{AiConfigSnapshot, EmbeddingBinding, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::switch::{StageError, StageRequest, resolve_target};
use gobby_core::embedding_generation::SwitchPhase;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

const BASE: &str = "http://127.0.0.1:9/v1";
const MODEL: &str = "fixture-embedding";
const CATALOG: &str = "qwen3-0.6b-q8";
const KEY: &str = "fixture-stage-plaintext";
const DIM: usize = 1024;
const SUFFIX: &str = "cafe4080";

struct FixtureHost {
    responses: Mutex<VecDeque<Result<HostResponse, TransportError>>>,
    calls: Mutex<Vec<HostRequest>>,
}

impl FixtureHost {
    fn new(responses: impl IntoIterator<Item = Result<HostResponse, TransportError>>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().collect()),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn paths(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.url.clone())
            .collect()
    }

    fn assert_drained(&self) {
        assert!(
            self.responses.lock().unwrap().is_empty(),
            "fixture responses were consumed"
        );
    }
}

impl AiHost for FixtureHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(request);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected provider request")
        })
    }

    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("provider staging must not spawn a process")
    }

    fn which(&self, _name: &str) -> Option<PathBuf> {
        panic!("provider staging must not search for executables")
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

fn response(status: StatusCode, payload: Value) -> Result<HostResponse, TransportError> {
    Ok(HostResponse {
        status,
        headers: HeaderMap::new(),
        body: serde_json::to_vec(&payload).unwrap().into(),
    })
}

fn ok(payload: Value) -> Result<HostResponse, TransportError> {
    response(StatusCode::OK, payload)
}

fn embedding(dim: usize, axis: usize) -> Result<HostResponse, TransportError> {
    let mut vector = vec![0.0; dim];
    vector[axis] = 1.0;
    ok(json!({"data": [{"embedding": vector}]}))
}

fn binding() -> EmbeddingBinding {
    EmbeddingBinding {
        model: "fixture-active".into(),
        api_base: Some(BASE.into()),
        api_key: Some(KEY.into()),
        dim: 768,
        query_prefix: None,
    }
}

fn request<'a>(provider: Option<&'a str>, model: Option<&'a str>) -> StageRequest<'a> {
    StageRequest {
        catalog_key: CATALOG,
        provider,
        model,
        api_base: Some(BASE),
    }
}

fn now() -> DateTime<Utc> {
    "2026-01-01T00:00:00Z".parse().unwrap()
}

#[tokio::test]
async fn switch_preflight_sends_batched_input_and_accepts_base64_vectors() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let vector: Vec<u8> = std::iter::once(1_f32)
        .chain(std::iter::repeat_n(0_f32, DIM - 1))
        .flat_map(f32::to_le_bytes)
        .collect();
    let host = FixtureHost::new([
        ok(json!({"data": [{"id": MODEL}]})),
        ok(json!({"data": [{"embedding": STANDARD.encode(vector)}]})),
    ]);

    let resolved = resolve_target(
        request(Some("vllm"), Some(MODEL)),
        &binding(),
        &host,
        now(),
        SUFFIX,
    )
    .await;

    host.assert_drained();
    let calls = host.calls.lock().unwrap();
    let probe: Value = serde_json::from_slice(&calls[1].body).unwrap();
    assert_eq!(
        probe,
        json!({"model": MODEL, "input": ["dim pre-flight"], "encoding_format": "base64"})
    );
    assert_eq!(resolved.unwrap().target_dim as usize, DIM);
}

#[tokio::test]
async fn provider_preflight_keeps_credentials_on_the_configured_origin() {
    let alternate = "https://other.example.test/v1";
    let configured = binding();
    let unkeyed = EmbeddingBinding {
        api_key: None,
        ..binding()
    };
    for (base, captured, expect_authorization) in
        [(BASE, &configured, true), (alternate, &unkeyed, false)]
    {
        let host = FixtureHost::new([ok(json!({"data": [{"id": MODEL}]})), embedding(DIM, 0)]);
        let resolved = resolve_target(
            StageRequest {
                api_base: Some(base),
                ..request(Some("vllm"), Some(MODEL))
            },
            captured,
            &host,
            now(),
            SUFFIX,
        )
        .await
        .expect("resolve the configured fixture target");

        assert_eq!(resolved.target_api_base.as_deref(), Some(base));
        host.assert_drained();
        let requests = host.calls.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for call in requests.iter() {
            assert_eq!(
                call.headers.contains_key(axum::http::header::AUTHORIZATION),
                expect_authorization,
            );
        }
    }

    let host = FixtureHost::new([]);
    for provider in [Some("vllm"), None] {
        assert_eq!(
            resolve_target(
                StageRequest {
                    api_base: Some(alternate),
                    ..request(provider, Some(MODEL))
                },
                &configured,
                &host,
                now(),
                SUFFIX,
            )
            .await,
            Err(StageError::CredentialOriginMismatch),
        );
    }
    assert!(host.paths().is_empty());
}

#[tokio::test]
async fn resumed_staging_refuses_a_persisted_origin_change_before_provider_work() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let mut saved = journal("lmstudio", 3);
    saved.target_api_base = Some("https://other.example.test/v1".into());
    let host = FixtureHost::new([]);
    let result = stage(saved, &binding(), &host, &harness.control).await;
    harness.finish();

    assert!(matches!(result, Err(StageError::CredentialOriginMismatch)));
    assert!(host.paths().is_empty());
}

#[tokio::test]
async fn start_resolves_provider_and_live_model_like_python() {
    let captured = binding();
    let vllm = FixtureHost::new([
        ok(json!({"data":[{"id":"other"},{"id":MODEL}]})),
        embedding(DIM, 0),
    ]);
    let target = resolve_target(
        request(Some("vllm"), Some(MODEL)),
        &captured,
        &vllm,
        now(),
        SUFFIX,
    )
    .await
    .expect("explicit served model resolves despite another served model");
    assert_eq!(target.provider, "vllm");
    assert_eq!(target.target_model, MODEL);
    assert_eq!(target.target_dim, DIM as u32);
    assert_eq!(target.run_id, format!("{DIM}-{SUFFIX}"));
    assert_eq!(target.phase, SwitchPhase::Staging);
    assert_eq!(target.target_api_base.as_deref(), Some(BASE));
    assert_eq!(
        vllm.paths(),
        [format!("{BASE}/models"), format!("{BASE}/embeddings")]
    );
    vllm.assert_drained();

    let studio = FixtureHost::new([embedding(3, 0)]);
    let target = resolve_target(
        request(Some("lmstudio"), Some(MODEL)),
        &captured,
        &studio,
        now(),
        SUFFIX,
    )
    .await
    .expect("explicit Studio model bypasses listing and measures dimension");
    assert_eq!(target.target_model, MODEL);
    assert_eq!(target.target_dim, 3);
    assert_eq!(target.run_id, format!("3-{SUFFIX}"));
    assert_eq!(studio.paths(), [format!("{BASE}/embeddings")]);
    studio.assert_drained();

    let one = FixtureHost::new([
        ok(
            json!({"models":[{"type":"llm","loaded_instances":[{"id":"chat"}]},{"type":"embedding","loaded_instances":[{"id":MODEL}]}]}),
        ),
        embedding(4, 0),
    ]);
    let target = resolve_target(
        request(Some("lmstudio"), None),
        &captured,
        &one,
        now(),
        SUFFIX,
    )
    .await
    .expect("exactly one loaded embedding is selected");
    assert_eq!(target.target_model, MODEL);
    assert_eq!(target.target_dim, 4);
    one.assert_drained();

    for (payload, expected) in [
        (
            json!({"models":[]}),
            StageError::LmStudioLoadedModelCount(0),
        ),
        (
            json!({"models":[{"type":"embedding","loaded_instances":[{"id":"one"},{"id":"two"}]}]}),
            StageError::LmStudioLoadedModelCount(2),
        ),
        (json!({"models":false}), StageError::InvalidResponse),
    ] {
        let host = FixtureHost::new([ok(payload)]);
        assert_eq!(
            resolve_target(
                request(Some("lmstudio"), None),
                &captured,
                &host,
                now(),
                SUFFIX
            )
            .await,
            Err(expected)
        );
        host.assert_drained();
    }

    let wrong_dim = FixtureHost::new([ok(json!({"data":[{"id":MODEL}]})), embedding(3, 0)]);
    assert_eq!(
        resolve_target(
            request(Some("vllm"), None),
            &captured,
            &wrong_dim,
            now(),
            SUFFIX
        )
        .await,
        Err(StageError::DimensionMismatch)
    );
    wrong_dim.assert_drained();

    let automatic = FixtureHost::new([
        response(StatusCode::NOT_FOUND, json!({})),
        response(StatusCode::NOT_FOUND, json!({})),
        ok(json!({"data":[{"id":MODEL,"owned_by":"vllm"}]})),
        ok(json!({"data":[{"id":MODEL}]})),
        embedding(DIM, 0),
    ]);
    let target = resolve_target(request(None, None), &captured, &automatic, now(), SUFFIX)
        .await
        .expect("fingerprint vLLM before selecting its served model");
    assert_eq!(target.provider, "vllm");
    assert_eq!(target.target_model, MODEL);
    automatic.assert_drained();
}

#[tokio::test]
async fn auto_detection_reports_an_unset_api_base() {
    let captured = EmbeddingBinding {
        api_base: None,
        api_key: None,
        ..binding()
    };
    let request = StageRequest {
        api_base: None,
        ..request(None, None)
    };
    let host = FixtureHost::new([]);
    let error = resolve_target(request, &captured, &host, now(), SUFFIX)
        .await
        .expect_err("an unset endpoint cannot be identified");
    host.assert_drained();
    assert_eq!(
        error.to_string(),
        "Cannot identify the embedding server at (unset api_base); pass --provider explicitly."
    );
}

#[tokio::test]
async fn auto_detection_reports_only_the_configured_origin() {
    let captured = EmbeddingBinding {
        api_base: Some("http://127.0.0.1:9/private/v1?token=fixture-query#fixture-fragment".into()),
        ..binding()
    };
    let host = FixtureHost::new((0..3).map(|_| response(StatusCode::NOT_FOUND, json!({}))));
    let error = resolve_target(request(None, None), &captured, &host, now(), SUFFIX)
        .await
        .expect_err("three unsuccessful probes cannot identify the embedding server");
    host.assert_drained();
    assert_eq!(
        error.to_string(),
        "Cannot identify the embedding server at http://127.0.0.1:9; pass --provider explicitly."
    );
}

use gobby_ai::switch::coordinator::{
    CoordinatorError, EmbeddingSwitchCoordinator, SwitchControl, SwitchRun, SwitchRunInput,
    SwitchRunner,
};
use gobby_ai::switch::{StageOutcome, stage};
use gobby_core::embedding_generation::{EmbeddingGenerationSnapshot, SwitchJournal};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_runtime::config::ActiveState;
use gobby_runtime::config_write::{ConfigWrite, commit};
use gobby_runtime::embedding_switch::EmbeddingSwitchJournal;
use gobby_runtime::json::Json;
use gobby_runtime::secrets::{SecretError, SecretStore};
use gobby_runtime::validation::candidate::ConfigPatch;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

const WATCHDOG: Duration = Duration::from_secs(10);
const PROMPT: &str = "fixture search: ";

fn journal(provider: &str, dim: u32) -> SwitchJournal {
    SwitchJournal {
        run_id: format!("{dim}-{SUFFIX}"),
        catalog_key: CATALOG.into(),
        target_dim: dim,
        target_model: MODEL.into(),
        target_query_prefix: Some(PROMPT.into()),
        target_api_base: Some(BASE.into()),
        provider: provider.into(),
        phase: SwitchPhase::Staging,
        started_at: now().to_rfc3339(),
        updated_at: now().to_rfc3339(),
        old_catalog_id: None,
        old_dim: Some(768),
        old_physical_names: Default::default(),
        physical_names: Default::default(),
        caught_up_watermark: 0,
        error: None,
    }
}

struct StageDb {
    pool: Arc<Pool>,
    secrets: Arc<SecretStore>,
    _home: tempfile::TempDir,
    _run: RunDatabase,
}

impl StageDb {
    fn new() -> Option<Self> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => return None,
            Err(error) => panic!("{error}"),
        };
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("isolated hub");
        let run = start_run_database(&guard).expect("isolated stage database");
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("run database connection");
        SchemaRunner::new(&mut client, "public")
            .and_then(|runner| {
                runner
                    .with_catalog_lock_wait(
                        SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                        SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                    )
                    .apply()
            })
            .expect("test schema");
        let pool = Arc::new(
            Pool::build(
                run.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-test-switch-stage".into(),
                    acquire_timeout: WATCHDOG,
                },
            )
            .expect("isolated pool"),
        );
        let home = tempfile::tempdir().expect("secret store fixture directory");
        let secrets = Arc::new(SecretStore::new(pool.clone(), home.path().to_path_buf()));
        Some(Self {
            pool,
            secrets,
            _home: home,
            _run: run,
        })
    }

    fn coordinator(&self, runner: Arc<dyn SwitchRunner>) -> Arc<EmbeddingSwitchCoordinator> {
        Arc::new(EmbeddingSwitchCoordinator::new(
            self.pool.clone(),
            self.secrets.clone(),
            runner,
        ))
    }
}

struct ControlRunner(mpsc::UnboundedSender<(SwitchControl, oneshot::Sender<Result<(), String>>)>);

impl SwitchRunner for ControlRunner {
    fn run(&self, SwitchRunInput { control, .. }: SwitchRunInput) -> SwitchRun<'_> {
        Box::pin(async move {
            let (finish, finished) = oneshot::channel();
            self.0
                .send((control, finish))
                .map_err(|_| "control receiver closed".to_owned())?;
            finished
                .await
                .map_err(|_| "control fixture dropped".to_owned())?
        })
    }
}

struct Harness {
    control: SwitchControl,
    finish: oneshot::Sender<Result<(), String>>,
    coordinator: Arc<EmbeddingSwitchCoordinator>,
    db: StageDb,
}

impl Harness {
    async fn new() -> Option<Self> {
        let db = tokio::task::spawn_blocking(StageDb::new).await.unwrap()?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let coordinator = db.coordinator(Arc::new(ControlRunner(tx)));
        coordinator
            .start(journal("vllm", 3), binding())
            .await
            .expect("launch live staging journal");
        let (control, finish) = tokio::time::timeout(WATCHDOG, rx.recv())
            .await
            .expect("runner started")
            .expect("runner sent control");
        Some(Self {
            control,
            finish,
            coordinator,
            db,
        })
    }

    fn finish(self) {
        self.finish
            .send(Ok(()))
            .expect("control runner still waiting");
    }

    async fn assert_redacted_failure(self, error: StageError) {
        let coordinator = self.coordinator.clone();
        let abort = tokio::spawn(async move { coordinator.abort(None).await });
        tokio::time::timeout(WATCHDOG, self.control.abort_requested())
            .await
            .expect("coordinator forwards abort");
        let snapshot = EmbeddingGenerationSnapshot::read(&self.db.pool)
            .await
            .unwrap();
        let mut persisted = journal("vllm", 3);
        persisted.error = Some(error.to_string());
        EmbeddingSwitchJournal::new(&self.db.pool, &self.db.secrets)
            .compare_and_set_switch_journal(
                snapshot.revision,
                Some(&persisted.run_id),
                Some(&persisted),
            )
            .await
            .expect("write failure category through the journal authority");
        self.finish
            .send(Err(error.to_string()))
            .expect("runner is pending abort");
        let reply = tokio::time::timeout(WATCHDOG, abort)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(reply.status, "failed");
        assert!(!reply.message.contains(KEY));
        let status = self
            .coordinator
            .status()
            .await
            .expect("read persisted switch status");
        assert!(status.message.contains(&error.to_string()));
        assert!(!status.message.contains(KEY));
        let snapshot = EmbeddingGenerationSnapshot::read(&self.db.pool)
            .await
            .unwrap();
        let stored = snapshot
            .rows
            .into_iter()
            .find(|row| row.key == "ai.embeddings.switch_run")
            .expect("persisted failure journal");
        let document: SwitchJournal = serde_json::from_value(stored.value.clone()).unwrap();
        assert_eq!(document.error.as_deref(), Some(error.to_string().as_str()));
        assert!(!stored.value.to_string().contains(KEY));
    }
}

fn valid_probe() -> [Result<HostResponse, TransportError>; 4] {
    [
        embedding(3, 0),
        embedding(3, 0),
        embedding(3, 0),
        embedding(3, 1),
    ]
}

#[derive(Default)]
struct RecordingSecrets {
    opens: Mutex<Vec<(String, Vec<u8>)>>,
}

impl SecretSource for RecordingSecrets {
    fn open_sealed<'a>(
        &'a self,
        token: &'a str,
        aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        Box::pin(async move {
            self.opens.lock().unwrap().push((token.into(), aad.into()));
            if token == "fixture-stage-sealed"
                && aad == b"config-binding:stage-fixture:ai.embeddings.api_key:fp-stage"
            {
                Ok(KEY.as_bytes().to_vec())
            } else {
                Err(SecretError::InvalidToken)
            }
        })
    }

    fn secret<'a>(&'a self, _name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("a captured sealed binding must not fall back to a live named secret")
    }
}

fn captured_snapshot() -> AiConfigSnapshot {
    AiConfigSnapshot::from_active(ActiveState {
        revision: 41,
        document: serde_json::from_value(json!({
            "desired_values": {},
            "active_values": {
                "ai.embeddings.api_base": BASE,
                "ai.embeddings.api_key": "$secret:stage-fixture",
                "ai.embeddings.model": "fixture-active",
                "ai.embeddings.dim": 768,
            },
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
            "desired_bindings": {},
            "active_bindings": {"ai.embeddings.api_key": {"reference":"$secret:stage-fixture", "fingerprint":"fp-stage", "sealed":"fixture-stage-sealed"}},
        })).expect("active configuration document"),
    }, "stage-fixture").expect("valid captured configuration")
}

fn assert_building(outcome: Result<StageOutcome, StageError>) {
    let StageOutcome::Building(advanced) =
        outcome.expect("a correctly staged model advances to building")
    else {
        panic!("a live switch unexpectedly aborted");
    };
    assert_eq!(advanced.phase, SwitchPhase::Building);
    assert_eq!(advanced.run_id, "3-cafe4080");
    assert_eq!(advanced.target_model, MODEL);
    assert!(advanced.error.is_none());
}

#[tokio::test]
async fn lmstudio_setup_uses_provider_api() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let captured = binding();
    let loaded = FixtureHost::new(
        [ok(
            json!({"models":[{"type":"embedding","key":MODEL,"loaded_instances":[{"id":MODEL}]}]}),
        )]
        .into_iter()
        .chain(valid_probe()),
    );
    assert_building(stage(journal("lmstudio", 3), &captured, &loaded, &harness.control).await);
    loaded.assert_drained();
    assert!(loaded.paths()[0].ends_with("/api/v1/models"));
    assert!(
        loaded
            .paths()
            .iter()
            .skip(1)
            .all(|path| path.ends_with("/v1/embeddings"))
    );

    let installed = FixtureHost::new(
        [
            ok(json!({"models":[{"type":"embedding","key":MODEL,"loaded_instances":[]}]})),
            ok(json!({"type":"embedding","instance_id":MODEL})),
        ]
        .into_iter()
        .chain(valid_probe()),
    );
    assert_building(
        stage(
            journal("lmstudio", 3),
            &captured,
            &installed,
            &harness.control,
        )
        .await,
    );
    installed.assert_drained();
    assert!(installed.paths()[1].ends_with("/api/v1/models/load"));

    let unsupported = FixtureHost::new([response(StatusCode::NOT_FOUND, json!({}))]);
    assert_eq!(
        stage(
            journal("lmstudio", 3),
            &captured,
            &unsupported,
            &harness.control
        )
        .await,
        Err(StageError::UnsupportedApi)
    );
    unsupported.assert_drained();
    harness.finish();
}

#[tokio::test]
async fn lmstudio_download_polls_until_completed() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let captured = binding();
    let download = FixtureHost::new([
        ok(json!({"models":[{"type":"embedding","key":format!("{MODEL}-other"),"loaded_instances":[{"id":format!("{MODEL}-other")}]}]})),
        ok(json!({"job_id":"fixture-job","status":"downloading"})),
        ok(json!({"job_id":"fixture-job","status":"downloading"})),
        ok(json!({"job_id":"fixture-job","status":"completed"})),
        ok(json!({"type":"embedding","instance_id":MODEL})),
    ].into_iter().chain(valid_probe()));
    assert_building(
        stage(
            journal("lmstudio", 3),
            &captured,
            &download,
            &harness.control,
        )
        .await,
    );
    download.assert_drained();
    let paths = download.paths();
    assert!(paths[1].ends_with("/api/v1/models/download"));
    assert!(paths[2].ends_with("/api/v1/models/download/status/fixture-job"));
    assert!(paths[3].ends_with("/api/v1/models/download/status/fixture-job"));
    assert!(paths[4].ends_with("/api/v1/models/load"));
    harness.finish();
}

#[tokio::test]
async fn lmstudio_loaded_instance_id_needs_no_setup() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let captured = binding();
    let loaded = FixtureHost::new(
        [ok(
            json!({"models":[{"type":"embedding","key":"fixture-embedding-key","loaded_instances":[{"id":MODEL}]}]}),
        )]
        .into_iter()
        .chain(valid_probe()),
    );
    assert_building(stage(journal("lmstudio", 3), &captured, &loaded, &harness.control).await);
    loaded.assert_drained();
    let paths = loaded.paths();
    assert!(paths[0].ends_with("/api/v1/models"));
    assert!(
        paths
            .iter()
            .skip(1)
            .all(|path| path.ends_with("/v1/embeddings")),
        "a loaded instance is neither downloaded nor loaded again"
    );
    harness.finish();
}

#[tokio::test]
async fn lmstudio_download_job_id_must_be_one_path_segment() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let captured = binding();
    for job in ["a/../b", "..", "", "a?b"] {
        let host = FixtureHost::new([
            ok(json!({"models":[]})),
            ok(json!({"job_id":job,"status":"downloading"})),
        ]);
        assert_eq!(
            stage(journal("lmstudio", 3), &captured, &host, &harness.control).await,
            Err(StageError::InvalidResponse),
            "job id {job:?} is refused before any status call"
        );
        host.assert_drained();
        assert_eq!(host.paths().len(), 2);
    }
    harness.finish();
}

#[tokio::test]
async fn ollama_and_passthrough_setup() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let captured = binding();
    let ollama = FixtureHost::new(
        [
            ok(json!({"models":[{"name":format!("{MODEL}-other")}]})),
            ok(json!({"status":"success"})),
        ]
        .into_iter()
        .chain(valid_probe()),
    );
    assert_building(stage(journal("ollama", 3), &captured, &ollama, &harness.control).await);
    ollama.assert_drained();
    let paths = ollama.paths();
    assert!(paths[0].ends_with("/api/tags"));
    assert!(paths[1].ends_with("/api/pull"));
    assert!(
        paths[2..]
            .iter()
            .all(|path| path.ends_with("/v1/embeddings"))
    );

    let already = FixtureHost::new(
        [ok(json!({"models":[{"name":MODEL}]}))]
            .into_iter()
            .chain(valid_probe()),
    );
    assert_building(stage(journal("ollama", 3), &captured, &already, &harness.control).await);
    already.assert_drained();
    assert!(
        !already
            .paths()
            .iter()
            .any(|path| path.ends_with("/api/pull"))
    );

    let passthrough = FixtureHost::new(valid_probe());
    assert_building(
        stage(
            journal("vllm", 3),
            &captured,
            &passthrough,
            &harness.control,
        )
        .await,
    );
    passthrough.assert_drained();
    assert!(
        passthrough
            .paths()
            .iter()
            .all(|path| path.ends_with("/v1/embeddings"))
    );
    harness.finish();
}

#[tokio::test]
async fn stage_validation_matches_python() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let secrets = RecordingSecrets::default();
    let captured = captured_snapshot()
        .embedding_binding(&secrets)
        .await
        .expect("open one captured binding");
    let target_host = FixtureHost::new([ok(json!({"data":[{"id":MODEL}]})), embedding(DIM, 0)]);
    let resolved = resolve_target(
        request(Some("vllm"), Some(MODEL)),
        &captured,
        &target_host,
        now(),
        SUFFIX,
    )
    .await
    .expect("resolve using the captured binding");
    target_host.assert_drained();
    assert_eq!(resolved.target_model, MODEL);
    assert!(target_host.calls.lock().unwrap().iter().all(|call| {
        call.headers
            .get("authorization")
            .and_then(|x| x.to_str().ok())
            == Some(format!("Bearer {KEY}").as_str())
    }));
    let valid = FixtureHost::new(valid_probe());
    assert_building(stage(journal("vllm", 3), &captured, &valid, &harness.control).await);
    valid.assert_drained();
    {
        let calls = valid.calls.lock().unwrap();
        assert!(calls.iter().all(|call| {
            call.headers
                .get("authorization")
                .and_then(|x| x.to_str().ok())
                == Some(format!("Bearer {KEY}").as_str())
        }));
        let inputs: Vec<String> = calls[1..]
            .iter()
            .map(|call| {
                let body: Value = serde_json::from_slice(&call.body).unwrap();
                let [Value::String(input)] = body["input"].as_array().unwrap().as_slice() else {
                    panic!("expected exactly one text in the embedding request");
                };
                input.clone()
            })
            .collect();
        assert!(inputs[0].starts_with(PROMPT));
        assert!(inputs[1..].iter().all(|input| !input.starts_with(PROMPT)));
    }
    let wrong_dim = FixtureHost::new([embedding(2, 0)]);
    assert_eq!(
        stage(journal("vllm", 3), &captured, &wrong_dim, &harness.control).await,
        Err(StageError::DimensionMismatch)
    );
    wrong_dim.assert_drained();
    let smoke = FixtureHost::new([
        embedding(3, 0),
        embedding(3, 0),
        embedding(3, 1),
        embedding(3, 0),
    ]);
    assert_eq!(
        stage(journal("vllm", 3), &captured, &smoke, &harness.control).await,
        Err(StageError::SemanticSmoke)
    );
    smoke.assert_drained();
    let failure = FixtureHost::new([Err(TransportError::Other(KEY.into()))]);
    let error = stage(journal("vllm", 3), &captured, &failure, &harness.control)
        .await
        .expect_err("a provider failure cannot advance the stage");
    assert!(!error.to_string().contains(KEY));
    assert_eq!(
        secrets.opens.lock().unwrap().len(),
        1,
        "resolve and stage use the same captured credential"
    );
    harness.assert_redacted_failure(error).await;
}

#[tokio::test]
async fn openai_without_api_base_refuses_probe_without_contacting_host() {
    let Some(harness) = Harness::new().await else {
        return;
    };
    let captured = binding();
    for provider in ["openai", "openai-compatible"] {
        let mut target = journal(provider, 3);
        target.target_api_base = None;
        target.target_model = CATALOG.into();
        let host = FixtureHost::new([]);
        assert_eq!(
            stage(target, &captured, &host, &harness.control).await,
            Err(StageError::DimensionMismatch),
            "provider {provider} cannot probe a catalog model without a target API base"
        );
        assert!(host.paths().is_empty());
        host.assert_drained();
    }
    harness.finish();
}

struct BlockingHost {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    calls: Mutex<Vec<String>>,
}

impl AiHost for BlockingHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(request.url);
            self.entered.notify_one();
            self.release.notified().await;
            embedding(3, 0)
        })
    }

    fn run(
        &self,
        _argv: &[&str],
        _timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("staging must not launch a local process")
    }

    fn which(&self, _name: &str) -> Option<PathBuf> {
        panic!("staging must not check for a local executable")
    }

    fn jitter(&self, low: f64, _high: f64) -> f64 {
        low
    }
}

struct BlockingRunner {
    host: Arc<BlockingHost>,
    control: mpsc::UnboundedSender<SwitchControl>,
    outcome: mpsc::UnboundedSender<Result<StageOutcome, StageError>>,
}

impl SwitchRunner for BlockingRunner {
    fn run(
        &self,
        SwitchRunInput {
            journal,
            binding,
            control,
        }: SwitchRunInput,
    ) -> SwitchRun<'_> {
        Box::pin(async move {
            self.control
                .send(control.clone())
                .map_err(|_| "control receiver closed".to_owned())?;
            let binding = binding.ok_or_else(|| "staging binding missing".to_owned())?;
            let outcome = stage(journal, &binding, self.host.as_ref(), &control).await;
            let result = outcome.as_ref().map(|_| ()).map_err(ToString::to_string);
            self.outcome
                .send(outcome)
                .map_err(|_| "outcome receiver closed".to_owned())?;
            result
        })
    }
}

#[tokio::test]
async fn start_refuses_a_config_revision_changed_during_provider_preflight() {
    let Some(db) = tokio::task::spawn_blocking(StageDb::new).await.unwrap() else {
        return;
    };
    let before = EmbeddingGenerationSnapshot::read(&db.pool).await.unwrap();
    let host = Arc::new(BlockingHost {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        calls: Mutex::new(Vec::new()),
    });
    let (launches, mut launched) = mpsc::unbounded_channel();
    let coordinator = db.coordinator(Arc::new(ControlRunner(launches)));
    let start = {
        let coordinator = coordinator.clone();
        let host = host.clone();
        tokio::spawn(async move {
            coordinator
                .start_request(
                    request(Some("lmstudio"), Some(MODEL)),
                    binding(),
                    host.as_ref(),
                )
                .await
        })
    };
    tokio::time::timeout(WATCHDOG, host.entered.notified())
        .await
        .expect("start reaches the synthetic provider before admitting a journal");
    let patch = ConfigPatch {
        values: vec![(
            "ai.embeddings.api_base".into(),
            Json::from(&json!("https://new.example.test/v1")),
        )],
        unset: Default::default(),
        secrets: Vec::new(),
    };
    let changed = commit(
        &db.pool,
        &db.secrets,
        &ConfigWrite {
            patch: &patch,
            expected_revision: before.revision,
            source: "fixture",
            allow_internal: true,
            namespace: None,
        },
    )
    .await;
    host.release.notify_one();
    let result = tokio::time::timeout(WATCHDOG, start)
        .await
        .unwrap()
        .unwrap();
    let changed = changed.expect("config advances while no switch journal exists");

    assert!(changed.revision > before.revision);
    assert_eq!(result, Err(CoordinatorError::Unavailable));
    assert_eq!(coordinator.status().await.unwrap().status, "not_found");
    assert!(launched.try_recv().is_err());
}

#[tokio::test]
async fn abort_during_staging_matches_python() {
    let Some(db) = tokio::task::spawn_blocking(StageDb::new).await.unwrap() else {
        return;
    };
    let host = Arc::new(BlockingHost {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        calls: Mutex::new(Vec::new()),
    });
    let (control_tx, mut controls) = mpsc::unbounded_channel();
    let (outcome_tx, mut outcomes) = mpsc::unbounded_channel();
    let coordinator = db.coordinator(Arc::new(BlockingRunner {
        host: host.clone(),
        control: control_tx,
        outcome: outcome_tx,
    }));
    let started = tokio::time::timeout(WATCHDOG, coordinator.start(journal("vllm", 3), binding()))
        .await
        .expect("start returns without waiting for provider")
        .expect("start the staging task");
    assert_eq!(started.status, "started");
    assert!(!started.message.contains(KEY));
    let control = tokio::time::timeout(WATCHDOG, controls.recv())
        .await
        .unwrap()
        .expect("live control");
    tokio::time::timeout(WATCHDOG, async {
        tokio::select! {
            _ = host.entered.notified() => {},
            result = outcomes.recv() => panic!("stage must reach provider before completing: {result:?}"),
        }
    }).await.expect("staging reaches provider before the watchdog");
    let abort = {
        let coordinator = coordinator.clone();
        tokio::spawn(async move { coordinator.abort(None).await })
    };
    tokio::time::timeout(WATCHDOG, control.abort_requested())
        .await
        .expect("abort is observed while remote request is pending");
    assert!(
        !abort.is_finished(),
        "cleanup cannot complete until remote operation returns"
    );
    host.release.notify_one();
    assert_eq!(
        tokio::time::timeout(WATCHDOG, outcomes.recv())
            .await
            .unwrap(),
        Some(Ok(StageOutcome::Aborted))
    );
    let reply = tokio::time::timeout(WATCHDOG, abort)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(reply.status, "aborted");
    assert!(!reply.message.contains(KEY));
    assert_eq!(
        *host.calls.lock().unwrap(),
        [format!("{BASE}/embeddings")],
        "abort precedes building, smoke and unload"
    );
}

struct RecordingRunner {
    host: Arc<FixtureHost>,
    pool: Arc<Pool>,
    secrets: Arc<SecretStore>,
    outcome: mpsc::UnboundedSender<Result<StageOutcome, StageError>>,
}

impl SwitchRunner for RecordingRunner {
    fn run(
        &self,
        SwitchRunInput {
            journal,
            binding,
            control,
        }: SwitchRunInput,
    ) -> SwitchRun<'_> {
        Box::pin(async move {
            let binding = binding.ok_or_else(|| "staging binding missing".to_owned())?;
            let outcome = gobby_ai::switch::stage_and_record(
                journal,
                &binding,
                self.host.as_ref(),
                &control,
                &self.pool,
                &self.secrets,
            )
            .await;
            let result = outcome.as_ref().map(|_| ()).map_err(ToString::to_string);
            self.outcome
                .send(outcome)
                .map_err(|_| "outcome receiver closed".to_owned())?;
            result
        })
    }
}

#[tokio::test]
async fn coordinator_start_captures_once_and_records_sanitized_stage_error() {
    let Some(db) = tokio::task::spawn_blocking(StageDb::new).await.unwrap() else {
        return;
    };
    let secrets = RecordingSecrets::default();
    let captured = captured_snapshot()
        .embedding_binding(&secrets)
        .await
        .expect("open one captured binding");
    let stage_host = Arc::new(FixtureHost::new([Err(TransportError::Other(KEY.into()))]));
    let (outcome_tx, mut outcomes) = mpsc::unbounded_channel();
    let coordinator = db.coordinator(Arc::new(RecordingRunner {
        host: stage_host.clone(),
        pool: db.pool.clone(),
        secrets: db.secrets.clone(),
        outcome: outcome_tx,
    }));
    let resolve_host = FixtureHost::new([ok(json!({"data":[{"id":MODEL}]})), embedding(DIM, 0)]);
    let started = tokio::time::timeout(
        WATCHDOG,
        coordinator.start_request(
            request(Some("vllm"), Some(MODEL)),
            captured.clone(),
            &resolve_host,
        ),
    )
    .await
    .expect("start resolves within the watchdog")
    .expect("start resolves and launches the switch");
    resolve_host.assert_drained();
    assert_eq!(started.status, "started");
    let run_id = started.run_id.expect("started run id");
    assert!(run_id.starts_with(&format!("{DIM}-")));
    assert_eq!(run_id.len(), format!("{DIM}-").len() + 8);
    assert!(resolve_host.calls.lock().unwrap().iter().all(|call| {
        call.headers
            .get("authorization")
            .and_then(|x| x.to_str().ok())
            == Some(format!("Bearer {KEY}").as_str())
    }));

    let outcome = tokio::time::timeout(WATCHDOG, outcomes.recv())
        .await
        .expect("staging finishes")
        .expect("runner reports its outcome");
    let error = outcome.expect_err("a failed probe cannot advance the stage");
    assert_eq!(error, StageError::DimensionMismatch);
    stage_host.assert_drained();
    assert_eq!(
        secrets.opens.lock().unwrap().len(),
        1,
        "resolution and staging share the one captured credential"
    );

    let status = tokio::time::timeout(WATCHDOG, async {
        loop {
            let status = coordinator.status().await.expect("read switch status");
            if status.status != "running" {
                break status;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the runner settles");
    assert_eq!(status.status, "staging");
    assert!(status.message.contains("DimensionMismatch"));
    assert!(!status.message.contains(KEY));
    let snapshot = EmbeddingGenerationSnapshot::read(&db.pool).await.unwrap();
    let stored = snapshot
        .rows
        .into_iter()
        .find(|row| row.key == "ai.embeddings.switch_run")
        .expect("persisted failure journal");
    assert!(!stored.value.to_string().contains(KEY));
    let document: SwitchJournal = serde_json::from_value(stored.value).unwrap();
    assert_eq!(document.run_id, run_id);
    assert_eq!(document.phase, SwitchPhase::Staging);
    assert_eq!(document.error.as_deref(), Some("DimensionMismatch"));
    assert_eq!(document.target_model, MODEL);

    let second_host = FixtureHost::new([ok(json!({"data":[{"id":MODEL}]})), embedding(DIM, 0)]);
    let refused = coordinator
        .start_request(request(Some("vllm"), Some(MODEL)), captured, &second_host)
        .await;
    assert_eq!(
        second_host.paths(),
        Vec::<String>::new(),
        "a persisted switch must be reported before a provider request",
    );
    assert_eq!(
        refused,
        Err(CoordinatorError::PersistedConflict {
            run_id,
            phase: SwitchPhase::Staging,
        }),
    );
}
