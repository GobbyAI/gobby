use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::TextGenerationService;
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use tokio::sync::watch;
use uuid::Uuid;

use super::discovery_vectors::{LOCAL, POINT, Vectors, catalog, hit};
use super::*;
use crate::mcp_runtime::{ContextHandles, no_node_name};

#[derive(Default)]
struct Model(Mutex<Vec<Value>>);

impl AiHost for Model {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async move {
            let body = serde_json::from_slice(&request.body).expect("generation request");
            self.0.lock().expect("generation requests").push(body);
            let reply = json!({"recommendations": [
                {"server": "private", "tool": "foreign_tool", "reason": "out of scope"},
                {"server": "shared", "tool": "inspect", "reason": "matches the task"}
            ]});
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: Default::default(),
                body: json!({"choices": [{"message": {"content": reply.to_string()}}]})
                    .to_string()
                    .into(),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the discovery fixture must not spawn a process")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("the discovery fixture does not set sealed values")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

#[test]
fn discovery_recommendation_renders_scoped_model_inputs_and_filters_model_output()
-> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        catalog(&hub).await?;
        hub.pool.get().await?.execute(
            "INSERT INTO prompts (id, name, content, scope, project_id)
             VALUES (gen_random_uuid(), 'fixture/llm', $1, 'project', $3::text::uuid),
                    (gen_random_uuid(), 'fixture/hybrid', $2, 'project', $3::text::uuid)",
            &[
                &"Task: {{ task_description }}. Visible: {{ available_servers }}",
                &"Task: {{ task_description }}. Candidates: {{ candidate_list }}. Limit: {{ top_k }}",
                &CALLER_PROJECT,
            ],
        ).await?;

        let synthetic_endpoint = json!({
            "ai.generation.endpoints.discovery-fixture.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.discovery-fixture.model": "fixture-model",
            "ai.generation.endpoints.discovery-fixture.protocol": "openai-compatible",
        });
        let document = serde_json::from_value(json!({
            "active_values": synthetic_endpoint,
            "active_bindings": {},
            "desired_values": {},
            "desired_bindings": {},
            "desired_overrides": {},
            "pending_restart_keys": [],
            "failed_live_keys": {},
        }))?;
        let config = AiConfigSnapshot::from_active(
            ActiveState { revision: 1, document },
            "mcp-discovery-fixture",
        )
        .expect("valid synthetic recommendation model configuration");
        let (_, config) = watch::channel(Some(Arc::new(config)));
        let host = Arc::new(Model::default());
        let model = TextGenerationService::new(AiState::new(
            config,
            Arc::new(NoSecrets),
            host.clone(),
        ));

        let vectors = Vectors::new(vec![hit(POINT, LOCAL, "shared", "inspect", 0.8)]).await?;
        let (mut epoch, mut extensions) = vectors.context_parts(&hub).await?;
        Arc::make_mut(&mut epoch.active_values).extend([
            ("recommend_tools.llm_prompt_path".into(), json!("fixture/llm")),
            ("recommend_tools.hybrid_rerank_prompt_path".into(), json!("fixture/hybrid")),
            (
                "recommend_tools.candidates".into(),
                json!(["endpoint:discovery-fixture/fixture-model"]),
            ),
        ]);
        extensions.insert(model);
        let mut handles = ContextHandles::new(None, epoch);
        handles.serve_pool = Some(Arc::clone(&hub.pool));
        let context = handles.install(extensions, GatewayMount::Native, no_node_name()).await;
        let fixture = Fixture::new(&hub).await;
        let door = fixture.discovery_door_with_context(Some(context));
        let rows = json!([{"server": "shared", "tool": "inspect", "reason": "matches the task"}]);

        let llm = Req::post(RECOMMEND, &json!({"task_description": "inspect the project"})).agent();
        assert_eq!(send(&door, &llm).await, ok(json!({
            "success": true, "task": "inspect the project", "search_mode": "llm",
            "recommendation": rows, "recommendations": rows, "available_servers": ["shared"],
        })));
        let hybrid = Req::post(RECOMMEND, &json!({
            "task_description": "inspect the project", "search_mode": "hybrid", "top_k": 1,
        })).agent();
        assert_eq!(send(&door, &hybrid).await, ok(json!({
            "success": true, "task": "inspect the project", "search_mode": "hybrid",
            "recommendation": rows, "recommendations": rows, "semantic_candidates": 1,
        })));
        let requests = host.0.lock().expect("generation requests");
        assert_eq!(requests.len(), 2);
        let expected_prompts = [
            "Task: inspect the project. Visible: shared",
            "Task: inspect the project. Candidates: - shared/inspect: Inspect a project. Limit: 1",
        ];
        for (request, expected) in requests.iter().zip(expected_prompts) {
            let mut prompts = request["messages"]
                .as_array()
                .expect("provider messages")
                .iter()
                .filter(|message| message["role"] == "user");
            assert_eq!(
                prompts.next().and_then(|message| message["content"].as_str()),
                Some(expected),
            );
            assert!(prompts.next().is_none(), "one user message per request");
        }
        assert!(fixture.log.relays().is_empty());
        Ok(())
    })
}

const CLASSIFIER_MODEL: &str = "classification-fixture";
const HYBRID_PROMPT: &str = "fixture/classified-hybrid";

struct Classifier {
    home: tempfile::TempDir,
    generation: Model,
    requests: Mutex<Vec<Value>>,
    probabilities: Vec<f64>,
    response_model: &'static str,
    second_batch_model: Option<&'static str>,
    reject_last_batch: bool,
    deadline_probe: bool,
    wire: Mutex<Vec<(usize, Duration)>>,
    first_batch_started: tokio::sync::Notify,
    first_batch_cancelled: AtomicBool,
}

struct MarkCancelled<'a>(&'a AtomicBool);

impl Drop for MarkCancelled<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl AiHost for Classifier {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        if !request.url.ends_with("/v1/systemone") {
            return self.generation.send(request);
        }
        Box::pin(async move {
            self.wire
                .lock()
                .expect("classifier wire metrics")
                .push((request.body.len(), request.timeouts.read));
            let body: Value = serde_json::from_slice(&request.body).expect("classifier request");
            let answers = body["questions"]
                .as_object()
                .expect("classifier questions")
                .keys()
                .map(|key| {
                    let index: usize = key
                        .strip_prefix('c')
                        .expect("positional key")
                        .parse()
                        .expect("position");
                    (
                        key.clone(),
                        json!({"type": "noul", "noul": self.probabilities[index]}),
                    )
                })
                .collect::<serde_json::Map<_, _>>();
            let model = if answers.contains_key("c64") {
                self.second_batch_model.unwrap_or(self.response_model)
            } else {
                self.response_model
            };
            self.requests
                .lock()
                .expect("classifier requests")
                .push(body);
            if self.deadline_probe {
                if answers.contains_key("c0") {
                    let _cancel = MarkCancelled(&self.first_batch_cancelled);
                    // Delay admission of the next sibling without advancing its own future.
                    std::thread::sleep(Duration::from_millis(80));
                    return std::future::pending().await;
                }
                return std::future::pending().await;
            }
            if self.reject_last_batch {
                if answers.contains_key("c64") {
                    self.first_batch_started.notified().await;
                    return Ok(HostResponse {
                        status: StatusCode::BAD_REQUEST,
                        headers: Default::default(),
                        body: Bytes::new(),
                    });
                }
                let _cancel = MarkCancelled(&self.first_batch_cancelled);
                self.first_batch_started.notify_one();
                return std::future::pending().await;
            }
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: Default::default(),
                body: json!({
                    "model": model,
                    "answers": answers,
                    "usage": {"input_tokens": 100},
                })
                .to_string()
                .into(),
            })
        })
    }

    fn run(
        &self,
        args: &[&str],
        timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        self.generation.run(args, timeout)
    }

    fn which(&self, executable: &str) -> Option<PathBuf> {
        self.generation.which(executable)
    }

    fn jitter(&self, low: f64, high: f64) -> f64 {
        self.generation.jitter(low, high)
    }
}

async fn seed_classifier_catalog(hub: &Hub) -> anyhow::Result<()> {
    use gobby_daemon::mcp::registry::{ServerRow, write};

    let local = CALLER_PROJECT.parse()?;
    let other = OTHER_PROJECT.parse()?;
    hub.pool
        .transaction(None, async |tx| -> anyhow::Result<()> {
            for (id, project_id, name) in [
                (LOCAL, local, "shared"),
                (super::discovery_vectors::FOREIGN, other, "private"),
            ] {
                assert!(
                    write::create(
                        tx,
                        &ServerRow {
                            id,
                            project_id,
                            name: name.into(),
                            transport: "stdio".into(),
                            url: None,
                            command: Some("fixture-command".into()),
                            args: None,
                            env: None,
                            headers: None,
                            enabled: true,
                            description: None,
                            requires_oauth: false,
                            oauth_provider: None,
                            connect_timeout: None,
                            template_id: None,
                            template_values: None,
                            runtime_hook: None,
                        }
                    )
                    .await?
                );
            }
            Ok(())
        })
        .await?;
    // The project prompt writer is internal to the runtime family. Seed its full row
    // and require the same public reader the recommender uses before running the case.
    hub.pool.get().await?.execute(
        "INSERT INTO prompts (id, name, description, content, version, variables, scope, source_path, project_id, enabled)
         VALUES (gen_random_uuid(), $1, '', $2, '1.0', NULL, 'project', NULL, $3::text::uuid, TRUE)",
        &[&HYBRID_PROMPT, &"Task: {{ task_description }}. Candidates: {{ candidate_list }}. Limit: {{ top_k }}", &CALLER_PROJECT],
    ).await?;
    gobby_templates::prompt_loader::load_prompt(&hub.pool, HYBRID_PROMPT, Some(CALLER_PROJECT))
        .await?;
    Ok(())
}

struct RerankCase<'a> {
    mode: &'a str,
    search_mode: &'a str,
    evaluated_model: &'a str,
    evaluated_backend: &'a str,
    response_model: &'static str,
    second_batch_model: Option<&'static str>,
    reject_last_batch: bool,
    deadline_probe: bool,
    request_limits: Option<(usize, usize)>,
    min_probability: f64,
    top_k: usize,
    probabilities: Vec<f64>,
}

impl Default for RerankCase<'_> {
    fn default() -> Self {
        Self {
            mode: "enforce",
            search_mode: "hybrid",
            evaluated_model: CLASSIFIER_MODEL,
            evaluated_backend: "response:classification-fixture",
            response_model: CLASSIFIER_MODEL,
            second_batch_model: None,
            reject_last_batch: false,
            deadline_probe: false,
            request_limits: None,
            min_probability: 0.7,
            top_k: 3,
            probabilities: vec![0.7, 0.9, 0.9, 0.69],
        }
    }
}

async fn classify_recommendations(
    hub: &Hub,
    case: RerankCase<'_>,
) -> anyhow::Result<(Value, Arc<Classifier>)> {
    seed_classifier_catalog(hub).await?;
    let host = Arc::new(Classifier {
        home: tempfile::tempdir()?,
        generation: Model::default(),
        requests: Mutex::new(Vec::new()),
        probabilities: case.probabilities,
        response_model: case.response_model,
        second_batch_model: case.second_batch_model,
        reject_last_batch: case.reject_last_batch,
        deadline_probe: case.deadline_probe,
        wire: Mutex::new(Vec::new()),
        first_batch_started: tokio::sync::Notify::new(),
        first_batch_cancelled: AtomicBool::new(false),
    });
    let mut hits: Vec<_> = (0..host.probabilities.len())
        .map(|index| {
            let tool = if index == 0 {
                "inspect".to_owned()
            } else {
                format!("inspect_{index}")
            };
            hit(
                Uuid::from_u128(0x2757_3000 + index as u128),
                LOCAL,
                "shared",
                &tool,
                0.9 - index as f32 * 0.001,
            )
        })
        .collect();
    hits.push(hit(
        POINT,
        super::discovery_vectors::FOREIGN,
        "private",
        "foreign_tool",
        0.99,
    ));
    let vectors = Vectors::new(hits).await?;
    let (mut epoch, mut extensions) = vectors.context_parts(hub).await?;
    let mut ai_values = json!({
        "ai.generation.endpoints.discovery-fixture.api_base": "http://127.0.0.1:9/v1",
        "ai.generation.endpoints.discovery-fixture.model": "fixture-model",
        "ai.generation.endpoints.discovery-fixture.protocol": "openai-compatible",
        "ai.decisions.api_base": "http://classification.test",
        "ai.decisions.wire_api": "systemone",
        "ai.decisions.model": CLASSIFIER_MODEL,
        "ai.decisions.identity_contract": "response_version",
        "ai.decisions.tool_rerank.mode": case.mode,
        "ai.decisions.tool_rerank.evaluated_model": case.evaluated_model,
        "ai.decisions.tool_rerank.evaluated_backend": case.evaluated_backend,
        "ai.decisions.tool_rerank.min_probability": case.min_probability,
        "recommend_tools.candidates": ["endpoint:discovery-fixture/fixture-model"],
    });
    if let Some((tokens, bytes)) = case.request_limits {
        ai_values["ai.decisions.max_input_tokens"] = json!(tokens);
        ai_values["ai.decisions.max_request_bytes"] = json!(bytes);
    }
    let document = serde_json::from_value(json!({
        "active_values": ai_values, "active_bindings": {}, "desired_values": {},
        "desired_bindings": {}, "desired_overrides": {}, "pending_restart_keys": [],
        "failed_live_keys": {},
    }))?;
    let config = AiConfigSnapshot::from_active(
        ActiveState {
            revision: epoch.revision,
            document,
        },
        "classified-discovery-fixture",
    )
    .map_err(|error| anyhow::anyhow!("invalid classifier fixture AI configuration: {error:?}"))?;
    let (_config_sender, receiver) = watch::channel(Some(Arc::new(config)));
    let ai = AiState::new(receiver, Arc::new(NoSecrets), host.clone());
    extensions.insert(TextGenerationService::new(Arc::clone(&ai)));
    extensions.insert(ai);
    Arc::make_mut(&mut epoch.active_values)
        .extend(ai_values.as_object().expect("active values").clone());
    Arc::make_mut(&mut epoch.active_values).insert(
        "recommend_tools.hybrid_rerank_prompt_path".into(),
        json!(HYBRID_PROMPT),
    );
    let mut handles = ContextHandles::new(None, epoch);
    handles.serve_pool = Some(Arc::clone(&hub.pool));
    handles.home = host.home.path().to_owned();
    let context = handles
        .install(extensions, GatewayMount::Native, no_node_name())
        .await;
    let fixture = Fixture::new(hub).await;
    let door = fixture.discovery_door_with_context(Some(context));
    let request = Req::post(RECOMMEND, &json!({
        "task_description": "inspect the project", "search_mode": case.search_mode, "top_k": case.top_k,
    })).agent();
    let response = send(&door, &request).await;
    assert_eq!(response.status, 200);
    assert!(fixture.log.relays().is_empty());
    Ok((response.body, host))
}

#[test]
fn discovery_batches_fit_the_encoded_wire_byte_limit() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        const MAX_INPUT_TOKENS: usize = 256;
        const MAX_REQUEST_BYTES: usize = 4 * MAX_INPUT_TOKENS + 3;
        const CANDIDATES: usize = 20;
        const TOP_K: usize = 10;
        let (response, host) = classify_recommendations(
            &hub,
            RerankCase {
                request_limits: Some((MAX_INPUT_TOKENS, MAX_REQUEST_BYTES)),
                probabilities: vec![0.8; CANDIDATES],
                top_k: TOP_K,
                ..RerankCase::default()
            },
        )
        .await?;
        assert_eq!(response["search_mode"], "decide", "{response}");
        assert_eq!(response["recommendations"].as_array().unwrap().len(), TOP_K);
        let wire = host.wire.lock().expect("classifier wire metrics");
        assert!(wire.len() > 1);
        assert!(
            wire.iter().all(|&(bytes, _)| bytes <= MAX_REQUEST_BYTES),
            "{wire:?}"
        );
        let requests = host.requests.lock().expect("classifier requests");
        let mut keys: Vec<_> = requests
            .iter()
            .flat_map(|body| {
                body["questions"]
                    .as_object()
                    .expect("classifier questions")
                    .keys()
                    .map(String::as_str)
            })
            .collect();
        keys.sort_unstable();
        let mut expected: Vec<_> = (0..CANDIDATES).map(|index| format!("c{index}")).collect();
        expected.sort_unstable();
        assert_eq!(keys, expected);
        Ok(())
    })
}

#[test]
fn discovery_classifier_batches_share_one_deadline() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let (response, host) = classify_recommendations(
            &hub,
            RerankCase {
                deadline_probe: true,
                probabilities: vec![0.9; 65],
                top_k: 33,
                ..RerankCase::default()
            },
        )
        .await?;
        assert_eq!(response["search_mode"], "hybrid", "{response}");
        assert!(host.first_batch_cancelled.load(Ordering::Acquire));
        let wire = host.wire.lock().expect("classifier wire metrics");
        let [(_, first), (_, second)] = wire.as_slice() else {
            panic!("expected both pending requests, got {wire:?}");
        };
        assert!(
            first.saturating_sub(*second) >= Duration::from_millis(70),
            "{wire:?}"
        );
        #[cfg(unix)]
        {
            let contents = std::fs::read_to_string(
                host.home.path().join("decisions/shadow/tool_rerank.jsonl"),
            )?;
            let record: Value = serde_json::from_str(&contents)?;
            assert_eq!(record["classifier"]["status"], "unavailable");
            assert_eq!(record["classifier"]["reason"], "timeout");
        }
        Ok(())
    })
}

#[cfg(not(unix))]
fn assert_shadow_record(host: &Classifier, _may_cancel: bool) -> anyhow::Result<()> {
    assert!(
        !host
            .home
            .path()
            .join("decisions/shadow/tool_rerank.jsonl")
            .try_exists()?
    );
    Ok(())
}

#[cfg(unix)]
fn assert_shadow_record(host: &Classifier, may_cancel: bool) -> anyhow::Result<()> {
    let directory = host.home.path().join("decisions/shadow");
    let path = directory.join("tool_rerank.jsonl");
    let contents = std::fs::read_to_string(&path)?;
    let mut lines = contents.lines();
    let record: Value = serde_json::from_str(lines.next().expect("one shadow record"))?;
    assert_eq!(lines.next(), None);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&directory)?.permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&path)?.permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(record["consumer"], "tool_rerank");
    assert_eq!(record["state"], json!({"request": "inspect the project"}));
    assert_eq!(
        record["propositions"],
        json!({
            "c0": "Tool `shared/inspect` (`Inspect a project`) materially applies to the request.",
            "c1": "Tool `shared/inspect_1` (`Inspect a project`) materially applies to the request.",
            "c2": "Tool `shared/inspect_2` (`Inspect a project`) materially applies to the request.",
            "c3": "Tool `shared/inspect_3` (`Inspect a project`) materially applies to the request.",
        })
    );
    assert_eq!(
        record["candidate_keys"],
        json!({
            "shared/inspect": "c0", "shared/inspect_1": "c1", "shared/inspect_2": "c2", "shared/inspect_3": "c3",
        })
    );
    assert_eq!(record["k"], 3);
    assert_eq!(
        record["incumbent"],
        json!({"status": "ok", "verdict": ["shared/inspect"]})
    );
    assert_eq!(
        record["content_hash"],
        "ce1274ea1852455822e118dff3364dd73aeb48663c0847320bdf3ba51ff3267a"
    );
    assert!(
        record
            .as_object()
            .expect("record")
            .contains_key("backend_identity")
    );
    if may_cancel && record["classifier"]["status"] == "unavailable" {
        assert_eq!(record["classifier"]["reason"], "cancelled");
        assert!(record["classifier"]["answers"].is_null());
        assert!(record["backend_identity"].is_null());
    } else {
        assert_eq!(record["classifier"]["status"], "ok");
        assert_eq!(
            record["backend_identity"],
            format!("response:{}", host.response_model)
        );
        assert_eq!(
            record["classifier"]["answers"],
            json!({
                "shared/inspect": 0.7, "shared/inspect_1": 0.9, "shared/inspect_2": 0.9, "shared/inspect_3": 0.69,
            })
        );
    }
    Ok(())
}

#[test]
fn discovery_enforces_classifier_order_floor_and_scope() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let (reply, host) = classify_recommendations(&hub, RerankCase::default()).await?;
        assert_eq!(reply["search_mode"], "decide", "{reply}");
        assert_eq!(reply["semantic_candidates"], 4);
        let rows = reply["recommendations"]
            .as_array()
            .expect("recommendations");
        assert_eq!(
            rows.iter()
                .map(|row| row["tool"].as_str())
                .collect::<Vec<_>>(),
            [Some("inspect_1"), Some("inspect_2"), Some("inspect")]
        );
        assert_eq!(reply["recommendation"], reply["recommendations"]);
        let requests = host.requests.lock().expect("classifier requests");
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]["state"],
            json!({"request": "inspect the project"})
        );
        assert_eq!(
            requests[0]["questions"]
                .as_object()
                .expect("questions")
                .len(),
            4
        );
        assert!(
            requests[0]["questions"]["c0"]["instructions"]
                .as_str()
                .expect("instruction")
                .contains("shared/inspect")
        );
        assert!(
            host.generation
                .0
                .lock()
                .expect("generation requests")
                .is_empty()
        );
        Ok(())
    })
}

#[test]
fn discovery_accepts_an_empty_classified_result() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let (reply, host) = classify_recommendations(
            &hub,
            RerankCase {
                min_probability: 0.95,
                ..RerankCase::default()
            },
        )
        .await?;
        assert_eq!(reply["search_mode"], "decide", "{reply}");
        assert_eq!(reply["recommendations"], json!([]));
        assert_eq!(reply["semantic_candidates"], 4);
        assert!(
            host.generation
                .0
                .lock()
                .expect("generation requests")
                .is_empty()
        );
        Ok(())
    })
}

#[test]
fn discovery_preserves_the_incumbent_on_backend_mismatch() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let (reply, host) = classify_recommendations(
            &hub,
            RerankCase {
                response_model: "unverified-backend-version",
                ..RerankCase::default()
            },
        )
        .await?;
        assert_eq!(reply["search_mode"], "hybrid", "{reply}");
        assert_eq!(
            reply["recommendations"],
            json!([
                {"server": "shared", "tool": "inspect", "reason": "matches the task"}
            ])
        );
        assert_eq!(host.requests.lock().expect("classifier requests").len(), 1);
        assert_eq!(
            host.generation.0.lock().expect("generation requests").len(),
            1
        );
        assert_shadow_record(&host, false)?;
        Ok(())
    })
}

#[test]
fn discovery_splits_classifier_batches_and_applies_top_k_after_ranking() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let (reply, host) = classify_recommendations(
            &hub,
            RerankCase {
                top_k: 33,
                probabilities: vec![0.8; 65],
                ..RerankCase::default()
            },
        )
        .await?;
        assert_eq!(reply["search_mode"], "decide", "{reply}");
        assert_eq!(reply["semantic_candidates"], 65);
        let rows = reply["recommendations"]
            .as_array()
            .expect("recommendations");
        assert_eq!(rows.len(), 33);
        assert_eq!(rows[32]["tool"], "inspect_32");
        let requests = host.requests.lock().expect("classifier requests");
        let mut sizes: Vec<_> = requests
            .iter()
            .map(|request| request["questions"].as_object().expect("questions").len())
            .collect();
        sizes.sort_unstable();
        assert_eq!(sizes, [1, 64]);
        Ok(())
    })
}

#[test]
fn discovery_keeps_the_incumbent_when_classifier_batches_disagree() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let (reply, host) = classify_recommendations(
            &hub,
            RerankCase {
                top_k: 33,
                probabilities: vec![0.8; 65],
                second_batch_model: Some("other-batch-version"),
                ..RerankCase::default()
            },
        )
        .await?;
        assert_eq!(reply["search_mode"], "hybrid", "{reply}");
        assert_eq!(
            reply["recommendations"],
            json!([
                {"server": "shared", "tool": "inspect", "reason": "matches the task"}
            ])
        );
        assert_eq!(host.requests.lock().expect("classifier requests").len(), 2);
        Ok(())
    })
}

#[test]
fn discovery_cancels_the_other_classifier_batch_on_rejection() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let (reply, host) = classify_recommendations(
            &hub,
            RerankCase {
                top_k: 33,
                probabilities: vec![0.8; 65],
                reject_last_batch: true,
                ..RerankCase::default()
            },
        )
        .await?;
        assert_eq!(reply["search_mode"], "hybrid", "{reply}");
        assert_eq!(host.requests.lock().expect("classifier requests").len(), 2);
        assert!(host.first_batch_cancelled.load(Ordering::SeqCst));
        assert_eq!(
            host.generation.0.lock().expect("generation requests").len(),
            1
        );
        Ok(())
    })
}

#[test]
fn discovery_shadow_keeps_the_incumbent_when_classifier_matches() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let (reply, host) = classify_recommendations(
            &hub,
            RerankCase {
                mode: "shadow",
                ..RerankCase::default()
            },
        )
        .await?;
        assert_eq!(reply["search_mode"], "hybrid", "{reply}");
        assert_eq!(
            reply["recommendations"],
            json!([
                {"server": "shared", "tool": "inspect", "reason": "matches the task"}
            ])
        );
        assert_shadow_record(&host, true)?;
        Ok(())
    })
}

#[test]
fn discovery_semantic_search_with_enforce_never_consults_classifier() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let (reply, host) = classify_recommendations(
            &hub,
            RerankCase {
                search_mode: "semantic",
                ..RerankCase::default()
            },
        )
        .await?;
        assert_eq!(reply["search_mode"], "semantic", "{reply}");
        assert_eq!(reply["total_results"], 3);
        assert!(
            host.requests
                .lock()
                .expect("classifier requests")
                .is_empty()
        );
        assert!(
            host.generation
                .0
                .lock()
                .expect("generation requests")
                .is_empty()
        );
        Ok(())
    })
}

#[test]
fn discovery_off_hybrid_keeps_incumbent_without_consulting_classifier() -> anyhow::Result<()> {
    let hub = Hub::start();
    hub.runtime.block_on(async {
        let (reply, host) = classify_recommendations(
            &hub,
            RerankCase {
                mode: "off",
                ..RerankCase::default()
            },
        )
        .await?;
        assert_eq!(reply["search_mode"], "hybrid", "{reply}");
        assert_eq!(
            reply["recommendations"],
            json!([
                {"server": "shared", "tool": "inspect", "reason": "matches the task"}
            ])
        );
        assert!(
            host.requests
                .lock()
                .expect("classifier requests")
                .is_empty()
        );
        assert_eq!(
            host.generation.0.lock().expect("generation requests").len(),
            1
        );
        Ok(())
    })
}
