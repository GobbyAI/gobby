//! The dream planner's model call, admitted settings and platform truth digest.

use std::{
    collections::VecDeque,
    convert::Infallible,
    future::pending,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::http::{HeaderMap, StatusCode};
use gobby_ai::{
    AiState,
    config::{AiConfigSnapshot, SecretSource},
    host::{AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError},
    llm::TextGenerationService,
};
use gobby_core::{
    family::{
        ConfigEpoch, ConfigEpochPublisher, ContextParts, DegradedServices, Extensions,
        FamilyContext, FramePublisher, PublishRefused, config_channel,
    },
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    route_family::BoxFut,
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_memory::dream::{
    Admission, DreamPlanner, DreamPlannerRequest, DreamRunRequest, DreamServiceConfig,
    MemoryDreamService, ServiceDreamPlanner, current_truth_digest,
};
use gobby_memory::serve_handles::DreamGeneration;
use gobby_runtime::{config::ActiveState, secrets::SecretError};
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use uuid::Uuid;

const FIRST: &str = "endpoint:fixture-first/first-model";
const SECOND: &str = "endpoint:fixture-second/second-model";
const DIGESTS: &str = include_str!("fixtures/dream_truth_digest.json");
const CONTRACT: &str = include_str!("../../gcore/assets/config/runtime_config_contract.json");

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        panic!("the dream planner publishes no frames")
    }
}

struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("synthetic endpoints are keyless")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

/// Answers each model call with the next reply, then never answers again.
struct Model {
    replies: Mutex<VecDeque<Value>>,
    bodies: Mutex<Vec<Value>>,
}

impl AiHost for Model {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            let body = serde_json::from_slice(&request.body).expect("model request JSON");
            self.bodies.lock().expect("model bodies").push(body);
            let reply = self.replies.lock().expect("model replies").pop_front();
            let Some(reply) = reply else {
                return pending().await;
            };
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: json!({"choices": [{"message": {"content": reply.to_string()}}]})
                    .to_string()
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("dream fixtures call only synthetic endpoints")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

struct Fixture {
    planner: ServiceDreamPlanner,
    context: FamilyContext,
    model: Arc<Model>,
    settings: Arc<ConfigEpochPublisher>,
}

impl Fixture {
    /// Dream settings are published to the family; the endpoints belong to the AI service.
    fn new(dream: Value, replies: Vec<Value>) -> Self {
        let model = Arc::new(Model {
            replies: Mutex::new(replies.into()),
            bodies: Mutex::default(),
        });
        let document = serde_json::from_value(json!({
            "active_values": {
                "ai.generation.endpoints.fixture-first.api_base": "http://127.0.0.1:9/v1",
                "ai.generation.endpoints.fixture-first.model": "first-model",
                "ai.generation.endpoints.fixture-first.protocol": "openai-compatible",
                "ai.generation.endpoints.fixture-second.api_base": "http://127.0.0.1:9/v1",
                "ai.generation.endpoints.fixture-second.model": "second-model",
                "ai.generation.endpoints.fixture-second.protocol": "openai-compatible",
                "ai.generation.profile_defaults.feature_low": [SECOND],
                "ai.generation.profile_defaults.feature_mid": [FIRST],
            },
            "active_bindings": {},
            "desired_values": {},
            "desired_bindings": {},
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
        }))
        .expect("synthetic AI settings");
        let snapshot = AiConfigSnapshot::from_active(
            ActiveState {
                revision: 1,
                document,
            },
            "dream-binding-test",
        )
        .expect("synthetic endpoints");
        let (_, snapshot) = watch::channel(Some(Arc::new(snapshot)));
        let host: Arc<dyn AiHost> = model.clone();
        let state = AiState::new(snapshot, Arc::new(NoSecrets), host);
        let mut extensions = Extensions::new();
        extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
        extensions.insert(DreamGeneration(Arc::new(TextGenerationService::new(state))));
        let (settings, config) = config_channel(epoch(1, dream));
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(NoPublisher),
            backend: None,
            lease: None,
            budget: None,
            serve_pool: None,
            config,
            home: PathBuf::new(),
            degraded: DegradedServices::default(),
            config_publisher: Arc::clone(&settings),
            startup: None,
            extensions,
        });
        Self {
            planner: ServiceDreamPlanner::new(context.clone()),
            context,
            model,
            settings,
        }
    }

    fn models(&self) -> Vec<Value> {
        let bodies = self.model.bodies.lock().expect("model bodies");
        bodies.iter().map(|body| body["model"].clone()).collect()
    }

    fn request(&self) -> DreamPlannerRequest {
        let mut request = request();
        request.settings = DreamServiceConfig::from_epoch(&self.context.config_epoch())
            .sweep
            .planner;
        request
    }
}

fn epoch(revision: i64, values: Value) -> ConfigEpoch {
    let Value::Object(values) = values else {
        panic!("settings are an object");
    };
    ConfigEpoch {
        revision,
        active_values: Arc::new(values),
    }
}

fn request() -> DreamPlannerRequest {
    DreamPlannerRequest {
        prompt: "Judge the synthetic memories.".into(),
        schema: json!({
            "type": "object",
            "required": ["actions"],
            "additionalProperties": false,
            "properties": {"actions": {"type": "array"}},
        }),
        profile: "memory.dream",
        settings: Default::default(),
        max_tokens: Some(321),
        deadline: Duration::from_secs(1),
    }
}

#[tokio::test]
async fn planner_sends_the_prompt_and_token_limit_to_the_configured_candidate() {
    let plan = json!({"actions": []});
    let fixture = Fixture::new(
        json!({"memory.dream.candidates": [SECOND]}),
        vec![plan.clone()],
    );
    assert_eq!(fixture.planner.generate(fixture.request()).await, Ok(plan));
    let bodies = fixture.model.bodies.lock().expect("model bodies");
    let [body] = bodies.as_slice() else {
        panic!("one model call, got {}", bodies.len());
    };
    assert_eq!(body["model"], "second-model");
    assert_eq!(body["max_tokens"], 321);
    let messages = body["messages"].as_array().expect("chat messages");
    assert!(
        messages
            .iter()
            .any(|message| message["content"] == "Judge the synthetic memories."),
        "{messages:?}"
    );
}

#[tokio::test]
async fn planner_uses_the_configured_profile_and_defaults_to_the_mid_tier() {
    let plan = json!({"actions": []});
    let unset = Fixture::new(json!({}), vec![plan.clone()]);
    assert_eq!(
        unset.planner.generate(unset.request()).await,
        Ok(plan.clone())
    );
    assert_eq!(unset.models(), ["first-model"]);

    let low = Fixture::new(
        json!({"memory.dream.profile": "feature_low"}),
        vec![plan.clone()],
    );
    assert_eq!(low.planner.generate(low.request()).await, Ok(plan));
    assert_eq!(low.models(), ["second-model"]);
}

#[tokio::test]
async fn new_planner_requests_use_candidates_from_the_current_settings() {
    let plan = json!({"actions": []});
    let fixture = Fixture::new(
        json!({"memory.dream.candidates": [FIRST]}),
        vec![plan.clone(), plan.clone()],
    );
    assert_eq!(
        fixture.planner.generate(fixture.request()).await,
        Ok(plan.clone()),
        "before the change"
    );
    let changed = epoch(2, json!({"memory.dream.candidates": [SECOND]}));
    let Ok(published) = fixture
        .settings
        .reload(|| async move { Ok::<_, Infallible>(changed) })
        .await;
    assert!(published, "the new candidates are published");
    assert_eq!(fixture.planner.generate(fixture.request()).await, Ok(plan));
    assert_eq!(fixture.models(), ["first-model", "second-model"]);
}

#[tokio::test]
async fn admitted_dream_keeps_its_planner_profile_and_candidates() {
    let database = tokio::task::spawn_blocking(|| {
        let url = database_url_for_tests().expect("set isolated test hub URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("use isolated test hub");
        let identity = schema_identity();
        let database = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("clone migrated database");
        connect_readwrite_without_grant(database.url())
            .expect("open private database")
            .batch_execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                 VALUES ('dream-planner-epoch-fixture', 1, 'fixture');
                 INSERT INTO projects (id, name)
                 VALUES ('64571513-169e-4129-b3ca-921d81326528', 'dream planner epoch');
                 INSERT INTO memories (id, project_id, content)
                 VALUES (gen_random_uuid(), '64571513-169e-4129-b3ca-921d81326528', 'epoch candidate');
                 INSERT INTO prompts (id, name, content, variables, scope)
                 VALUES (gen_random_uuid(), 'fixture/planner-epoch', '{{ candidates }}', '{}', 'global');",
            )
            .expect("seed a project, candidate and planner prompt");
        database
    })
    .await
    .expect("prepare planner epoch database");
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 3,
                application_name: "gobby-gdaemon-memory-planner-epoch-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("connect to the planner epoch database")
        .with_fence(WriteFence::new("dream-planner-epoch-fixture", 1)),
    );
    let project = Uuid::from_u128(0x64571513_169e_4129_b3ca_921d81326528);
    let cases = [
        (
            "memory.dream.profile",
            json!("feature_mid"),
            json!("feature_low"),
        ),
        (
            "memory.dream.candidates",
            json!([FIRST, {"candidate": SECOND, "reasoning_effort": "low"}]),
            json!([SECOND]),
        ),
    ];
    let mut observed = Vec::new();
    for (key, initial, changed) in cases {
        let mut values = json!({
            "memory.dream.enabled": true,
            "memory.dream.prompt_path": "fixture/planner-epoch",
            "memory.dream.related_evidence_enabled": false,
            "memory.dream.reconcile_after_apply": false,
        });
        values[key] = initial;
        let fixture = Fixture::new(values.clone(), vec![json!({"actions": []})]);
        let service = Arc::new(
            MemoryDreamService::new(
                Arc::clone(&pool),
                ServiceDreamPlanner::new(fixture.context.clone()),
                DreamServiceConfig::default(),
            )
            .with_context(fixture.context.clone()),
        );
        let request = DreamRunRequest {
            project_id: Some(project),
            dry_run: true,
            ..DreamRunRequest::default()
        };
        let Admission::Admitted(id) = service
            .admit(&request)
            .await
            .expect("admit a preview with the original settings")
        else {
            panic!("the isolated preview must be newly admitted");
        };
        let run = service
            .status(id)
            .await
            .unwrap()
            .expect("read admitted run");
        let candidates = values
            .get("memory.dream.candidates")
            .cloned()
            .unwrap_or_else(|| json!([]));
        assert_eq!(
            run.options["_admitted_planner"],
            json!({"profile": "feature_mid", "candidates": candidates})
        );
        values[key] = changed;
        let changed_epoch = epoch(2, values);
        let Ok(published) = fixture
            .settings
            .reload(|| async move { Ok::<_, Infallible>(changed_epoch) })
            .await;
        assert!(published, "publish {key} after admission");
        assert_eq!(fixture.context.config_epoch().revision, 2);
        let Admission::Coalesced(active) = service
            .admit(&request)
            .await
            .expect("repeat admission after a routing update")
        else {
            panic!("a routing update must preserve coalescing");
        };
        assert_eq!(active.run_id, id);
        let run = service
            .execute_run(id)
            .await
            .expect("execute admitted preview");
        assert_eq!(run.status, "completed", "preview for {key}");
        observed.push((key, fixture.models()));
    }
    assert_eq!(
        observed,
        ["memory.dream.profile", "memory.dream.candidates"]
            .map(|key| (key, vec![Value::from("first-model")])),
        "both model selections must use admission settings"
    );
}

#[tokio::test]
async fn planner_tries_the_next_candidate_after_a_reply_outside_the_schema() {
    let plan = json!({"actions": []});
    let fixture = Fixture::new(
        json!({"memory.dream.candidates": [FIRST, SECOND]}),
        vec![json!({"actions": "none"}), plan.clone()],
    );
    assert_eq!(fixture.planner.generate(fixture.request()).await, Ok(plan));
    assert_eq!(fixture.models(), ["first-model", "second-model"]);
}

#[tokio::test(start_paused = true)]
async fn planner_stops_at_the_request_deadline() {
    let fixture = Fixture::new(json!({"memory.dream.candidates": [FIRST]}), Vec::new());
    let outcome = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.planner.generate(fixture.request()),
    )
    .await;
    let error = outcome
        .expect("the request deadline beats the test watchdog")
        .expect_err("the model never answers");
    assert!(error.contains("total timeout"), "{error}");
    assert_eq!(fixture.models(), ["first-model"]);
}

#[tokio::test]
async fn planner_without_a_generation_service_fails_as_unavailable() {
    let planner = ServiceDreamPlanner::new(FamilyContext::unconfigured());
    let error = planner
        .generate(request())
        .await
        .expect_err("no service is bound");
    assert!(error.contains("unavailable"), "{error}");
}

#[tokio::test]
async fn planner_fails_cleanly_when_no_candidate_is_available() {
    let fixture = Fixture::new(
        json!({"memory.dream.candidates": ["endpoint:not-configured/none"]}),
        vec![json!({"actions": []})],
    );
    let outcome = fixture.planner.generate(fixture.request()).await;
    assert!(outcome.is_err(), "{outcome:?}");
    assert!(fixture.models().is_empty(), "no model is called");
}

/// Sweep policy settings, read back under their settings keys.
fn mapped(config: &DreamServiceConfig) -> Value {
    let sweep = &config.sweep;
    let limit = sweep.max_runtime.map(|limit| limit.as_secs());
    json!({
        "memory.dream.enabled": config.enabled,
        "memory.dream.include_global_memories": config.include_global_memories,
        "memory.dream.redream_after_hours": sweep.redream_after.as_secs() / 3600,
        "memory.dream.planner_batch_size": sweep.batch_size,
        "memory.dream.planner_batch_max_chars": sweep.batch_max_chars,
        "memory.dream.dry_run_max_candidates": sweep.dry_run_max_candidates,
        "memory.dream.prompt_path": sweep.prompt_path,
        "memory.dream.max_tokens": sweep.max_tokens,
        "memory.dream.min_action_confidence": sweep.min_action_confidence,
        "memory.dream.min_delete_confidence": sweep.min_delete_confidence,
        "memory.dream.min_rescope_confidence": sweep.min_rescope_confidence,
        "memory.dream.related_evidence_enabled": sweep.related_evidence_enabled,
        "memory.dream.related_evidence_top_k": sweep.evidence_top_k,
        "memory.dream.related_evidence_fetch_limit": sweep.evidence_fetch_limit,
        "memory.dream.evidence_channel_timeout_seconds":
            sweep.evidence_channel_timeout.as_secs_f64(),
        "memory.dream.evidence_phase_timeout_seconds": sweep.evidence_phase_timeout.as_secs_f64(),
        "memory.dream.evidence_retry_attempts": sweep.evidence_retry_attempts,
        "memory.dream.work_unit_timeout_seconds": sweep.work_unit_timeout.as_secs_f64(),
        "memory.dream.max_runtime_seconds": limit,
        "memory.dream.reconcile_after_apply": sweep.reconcile_after_apply,
        "memory.dream.reconcile_after_revert": config.reconcile_after_revert,
    })
}

#[test]
fn every_dream_setting_reaches_the_service_config() {
    let settings = json!({
        "memory.dream.enabled": false,
        "memory.dream.include_global_memories": false,
        "memory.dream.redream_after_hours": 7,
        "memory.dream.planner_batch_size": 6,
        "memory.dream.planner_batch_max_chars": 12_345,
        "memory.dream.dry_run_max_candidates": 44,
        "memory.dream.prompt_path": "memory/synthetic-dream",
        "memory.dream.max_tokens": 555,
        "memory.dream.min_action_confidence": 0.11,
        "memory.dream.min_delete_confidence": 0.22,
        "memory.dream.min_rescope_confidence": 0.33,
        "memory.dream.related_evidence_enabled": false,
        "memory.dream.related_evidence_top_k": 8,
        "memory.dream.related_evidence_fetch_limit": 19,
        "memory.dream.evidence_channel_timeout_seconds": 1.5,
        "memory.dream.evidence_phase_timeout_seconds": 2.5,
        "memory.dream.evidence_retry_attempts": 9,
        "memory.dream.work_unit_timeout_seconds": 3.5,
        "memory.dream.max_runtime_seconds": 66,
        "memory.dream.reconcile_after_apply": false,
        "memory.dream.reconcile_after_revert": false,
    });
    let config = DreamServiceConfig::from_epoch(&epoch(1, settings.clone()));
    assert_eq!(mapped(&config), settings);
}

#[test]
fn zero_and_negative_counts_and_timeouts_use_the_defaults() {
    let defaults = mapped(&DreamServiceConfig::from_epoch(&epoch(1, json!({}))));
    for value in [0, -3] {
        let mut settings = json!({});
        for name in [
            "redream_after_hours",
            "planner_batch_size",
            "planner_batch_max_chars",
            "dry_run_max_candidates",
            "max_tokens",
            "related_evidence_top_k",
            "related_evidence_fetch_limit",
            "evidence_channel_timeout_seconds",
            "evidence_phase_timeout_seconds",
            "evidence_retry_attempts",
            "work_unit_timeout_seconds",
            "max_runtime_seconds",
        ] {
            settings[format!("memory.dream.{name}")] = json!(value);
        }
        let config = DreamServiceConfig::from_epoch(&epoch(1, settings));
        assert_eq!(mapped(&config), defaults, "every value set to {value}");
    }
}

#[test]
fn whole_number_timeouts_are_read_as_seconds() {
    let config = DreamServiceConfig::from_epoch(&epoch(
        1,
        json!({"memory.dream.work_unit_timeout_seconds": 90}),
    ));
    assert_eq!(config.sweep.work_unit_timeout, Duration::from_secs(90));
}

fn contract_defaults() -> Map<String, Value> {
    fn collect(node: &Value, found: &mut Map<String, Value>) {
        match node {
            Value::Object(fields) => {
                if let (Some(Value::String(key)), Some(default)) =
                    (fields.get("key"), fields.get("default"))
                    && key.starts_with("memory.dream.")
                {
                    found.insert(key.clone(), default.clone());
                }
                fields.values().for_each(|value| collect(value, found));
            }
            Value::Array(items) => items.iter().for_each(|value| collect(value, found)),
            _ => {}
        }
    }
    let contract: Value = serde_json::from_str(CONTRACT).expect("settings contract");
    let mut found = Map::new();
    collect(&contract, &mut found);
    found
}

#[test]
fn unset_dream_settings_keep_the_contract_defaults() {
    let defaults = contract_defaults();
    let config = DreamServiceConfig::from_epoch(&epoch(1, json!({})));
    let Value::Object(mapped) = mapped(&config) else {
        panic!("mapped settings are an object");
    };
    for (key, value) in mapped {
        let expected = defaults.get(&key).unwrap_or(&Value::Null);
        let equal = match (value.as_f64(), expected.as_f64()) {
            (Some(value), Some(expected)) => value == expected,
            _ => value == *expected,
        };
        assert!(equal, "{key}: {value} is not the default {expected}");
    }
}

#[derive(Deserialize)]
struct DigestCase {
    daemon_port: u16,
    bind_host: String,
    digest: String,
}

/// Python's own output: a plain host, a padded one, an empty one, one that looks like a
/// secret, and two that overrun the length cap (one of them in two-byte characters).
#[test]
fn truth_digest_matches_python() {
    let cases: Vec<DigestCase> = serde_json::from_str(DIGESTS).expect("recorded digests");
    assert_eq!(cases.len(), 6);
    for case in cases {
        assert_eq!(
            current_truth_digest(case.daemon_port, &case.bind_host),
            case.digest,
            "bind host of {} bytes",
            case.bind_host.len()
        );
    }
}
