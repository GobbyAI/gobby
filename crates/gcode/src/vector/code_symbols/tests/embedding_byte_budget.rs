use super::*;
use crate::projection::sync::{ProjectionFileSyncOutcome, ProjectionTarget, sync_files_with_state};
use crate::vector::code_symbols::embedding::EmbeddingBackend;
use gobby_core::ai_context::{AiBindings, AiContext, AiLimiter, GrantAiState};
use gobby_core::config::{AiRouting, AiTuning, CapabilityBinding};
use serde_json::json;
use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

const LIMIT: usize = 16_777_216;
const PROJECT: &str = "project-1";
const PROVIDER: &str = "fixture-provider";
const MODEL: &str = "fixture-model";

struct MockHttp {
    addr: SocketAddr,
    requests: thread::JoinHandle<Vec<String>>,
}

impl MockHttp {
    fn start(respond: fn(&str, &str) -> (u16, Value)) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock bind");
        let addr = listener.local_addr().expect("mock address");
        let requests = thread::spawn(move || {
            let mut requests = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.expect("mock connection");
                let request = read_http_request(&mut stream);
                if request.is_empty() {
                    break;
                }
                let (headers, body) = request.split_once("\r\n\r\n").expect("HTTP request");
                let (status, response) = respond(headers, body);
                let response = response.to_string();
                write!(
                    stream,
                    "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .expect("write mock response");
                requests.push(request);
            }
            requests
        });
        Self { addr, requests }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn finish(self) -> Vec<String> {
        drop(TcpStream::connect(self.addr).expect("stop mock"));
        self.requests.join().expect("collect mock requests")
    }
}

fn body(request: &str) -> &str {
    request.split_once("\r\n\r\n").expect("HTTP request body").1
}

fn marked_vector(input: &Value) -> [f32; 2] {
    let input = input.as_str().expect("embedding text");
    if input.contains("vector_two") {
        [2.0, 0.5]
    } else {
        [1.0, 0.5]
    }
}

fn daemon_response(_: &str, body: &str) -> (u16, Value) {
    if body.len() > LIMIT {
        return (413, json!({"detail": "fixture daemon request too large"}));
    }
    let request: Value = serde_json::from_str(body).expect("daemon request JSON");
    let embeddings: Vec<_> = request["input"]
        .as_array()
        .expect("embedding list")
        .iter()
        .map(marked_vector)
        .collect();
    (
        200,
        json!({"embeddings": embeddings, "model": MODEL, "dim": 2}),
    )
}

fn qdrant_response(headers: &str, _: &str) -> (u16, Value) {
    if headers.starts_with("GET ") {
        return (
            200,
            json!({"result": {"config": {"params": {"vectors": {"size": 2, "distance": "Cosine"}}}}}),
        );
    }
    if headers
        .lines()
        .next()
        .is_some_and(|line| line.contains("/points/count"))
    {
        return (200, json!({"result": {"count": 1}, "status": "ok"}));
    }
    (
        200,
        json!({"result": {"operation_id": 1, "status": "completed"}}),
    )
}

fn daemon_context() -> AiContext {
    let binding = CapabilityBinding {
        routing: AiRouting::Daemon,
        transport: None,
        api_base: None,
        api_key: None,
        model: Some(MODEL.into()),
        provider: Some(PROVIDER.into()),
        task: None,
        language: None,
        target_lang: None,
        profile: None,
        candidates: None,
        reasoning_effort: None,
        verify_profile: None,
        verify_model: None,
        verify_api_key: None,
    };
    let mut bundle: gobby_core::grant::GrantBundle = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/runtime_grants/golden/direct_datastores.json"
    )))
    .expect("test grant");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("epoch")
        .as_secs() as i64;
    bundle.issued_at = now - 10;
    bundle.expires_at = now + 3_600;
    let bundle = bundle.with_checksum();
    AiContext {
        bindings: AiBindings {
            embed: binding.clone(),
            audio_transcribe: binding.clone(),
            audio_translate: binding.clone(),
            text_generate: binding,
        },
        tuning: AiTuning {
            max_concurrency: 1,
            keep_alive: None,
        },
        limiter: AiLimiter::new(1),
        project_id: Some(PROJECT.into()),
        grant: Some(GrantAiState {
            capabilities: bundle.capabilities.clone(),
            daemon_reachable: true,
            bundle,
        }),
        tool_loop_limits: Default::default(),
    }
}

fn with_daemon<T>(daemon: &MockHttp, test: impl FnOnce() -> T) -> T {
    let home = tempfile::tempdir().expect("daemon test home");
    std::fs::write(
        home.path().join("bootstrap.yaml"),
        "api_key: fixture-token\n",
    )
    .expect("test daemon bootstrap");
    let url = daemon.url();
    temp_env::with_vars(
        [
            ("GOBBY_HOME", Some(home.path().as_os_str())),
            ("GOBBY_DAEMON_URL", Some(std::ffi::OsStr::new(&url))),
            (gobby_core::local_token::AGENT_API_TOKEN_ENV, None),
        ],
        test,
    )
}

fn lifecycle(qdrant: &MockHttp, root: &std::path::Path) -> CodeSymbolVectorLifecycle {
    CodeSymbolVectorLifecycle::new(
        PROJECT.into(),
        QdrantConfig {
            url: Some(qdrant.url()),
            api_key: None,
        },
        daemon_context(),
        CodeVectorSettings::with_vector_dim(Some(2)),
    )
    .expect("test lifecycle")
    .with_project_root(root.to_owned())
}

fn source_symbol(root: &std::path::Path, id: &str, text: &str) -> Symbol {
    let file_path = format!("{id}.rs");
    std::fs::write(root.join(&file_path), text).expect("symbol source fixture");
    let mut symbol = test_symbol(None);
    symbol.id = id.into();
    symbol.name = id.into();
    symbol.file_path = file_path;
    symbol.byte_start = 0;
    symbol.byte_end = text.len();
    symbol.file_content_hash = gobby_core::indexing::content_hash(text.as_bytes());
    symbol
}

fn qdrant_points(requests: &[String]) -> Vec<(String, f64)> {
    requests
        .iter()
        .filter(|request| request.starts_with("PUT "))
        .flat_map(|request| {
            let data: Value = serde_json::from_str(body(request)).expect("Qdrant request JSON");
            data["points"]
                .as_array()
                .expect("Qdrant points")
                .iter()
                .map(|point| {
                    (
                        point["payload"]["symbol_id"]
                            .as_str()
                            .expect("symbol id")
                            .to_owned(),
                        point["vector"][0].as_f64().expect("first vector component"),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn daemon_embedding_batches_fit_serialized_budget() {
    let daemon = MockHttp::start(daemon_response);
    let mut input = [
        "vector_one: é\"\\\n\u{1}".to_owned(),
        "vector_two".to_owned(),
    ];
    let fixture_bytes = json!({
        "input": input,
        "is_query": false,
        "project_id": PROJECT,
        "provider": PROVIDER,
        "model": MODEL,
    })
    .to_string()
    .len();
    input[0].push_str(&"x".repeat(LIMIT - fixture_bytes));
    let (at_limit, above_limit) = with_daemon(&daemon, || {
        let backend = EmbeddingBackend::new(daemon_context().into()).expect("daemon backend");
        let at_limit = backend.embed_text_batch(&input);
        input[0].push('x');
        (at_limit, backend.embed_text_batch(&input))
    });
    let requests = daemon.finish();
    let sizes: Vec<_> = requests.iter().map(|request| body(request).len()).collect();
    assert_eq!(sizes.first(), Some(&LIMIT));
    assert!(
        sizes.iter().all(|&size| size <= LIMIT),
        "daemon body sizes: {sizes:?}"
    );
    for request in requests {
        let envelope: Value = serde_json::from_str(body(&request)).expect("request envelope");
        assert_eq!(envelope["project_id"], PROJECT);
        assert_eq!(envelope["provider"], PROVIDER);
        assert_eq!(envelope["model"], MODEL);
    }
    for result in [at_limit, above_limit] {
        assert_eq!(
            result.expect("ordered embeddings"),
            [[1.0, 0.5], [2.0, 0.5]]
        );
    }
}

#[test]
fn oversize_symbol_is_reported_and_rebuild_continues() {
    let daemon = MockHttp::start(daemon_response);
    let qdrant = MockHttp::start(qdrant_response);
    let root = tempfile::tempdir().expect("project root");
    let symbols = [
        source_symbol(root.path(), "vector_one", "fn one() {}"),
        source_symbol(root.path(), "unshippable", &"x".repeat(LIMIT)),
        source_symbol(root.path(), "vector_two", "fn two() {}"),
    ];
    let mut lifecycle = lifecycle(&qdrant, root.path());
    let mut outcomes = Vec::new();
    let result = with_daemon(&daemon, || {
        lifecycle.rebuild_symbols(&symbols, &mut |symbol, outcome| {
            outcomes.push((symbol.id.as_str().to_owned(), outcome));
        })
    });
    let requests = daemon.finish();
    let mutations = qdrant.finish();
    assert!(result.is_ok(), "rebuild aborted: {result:?}");
    let output = result.expect("rebuild output");
    assert_eq!(output.vectors_upserted, 2);
    assert!(output.summary.contains("oversize"), "{}", output.summary);
    assert_eq!(outcomes.len(), 3);
    assert!(
        outcomes
            .iter()
            .any(|(id, outcome)| id == "unshippable" && *outcome != RebuiltSymbol::Upserted)
    );
    assert!(
        requests
            .iter()
            .all(|request| !body(request).contains("unshippable"))
    );
    assert!(
        mutations
            .iter()
            .all(|request| !request.contains("/points/delete"))
    );
    assert_eq!(
        qdrant_points(&mutations),
        [("vector_one".into(), 1.0), ("vector_two".into(), 2.0)]
    );
}

#[test]
fn oversize_file_sync_keeps_previous_vectors() {
    let daemon = MockHttp::start(daemon_response);
    let qdrant = MockHttp::start(qdrant_response);
    let root = fixture_source_root();
    let bad_file = "src/lib.rs";
    let mut bad = vec![test_symbol(None); gobby_core::qdrant::DEFAULT_UPSERT_BATCH_SIZE];
    bad.push(test_symbol(Some("x".repeat(LIMIT))));
    let good = source_symbol(root.path(), "vector_two", "fn two() {}");
    let paths = [bad_file.to_owned(), good.file_path.clone()];
    let context = Context {
        database_url: "postgresql://127.0.0.1:1/unused".into(),
        project_root: root.path().to_owned(),
        project_id: PROJECT.into(),
        quiet: true,
        falkordb: None,
        qdrant: None,
        embedding: None,
        code_vectors: CodeVectorSettings::default(),
        machine_id: "fixture-machine".into(),
        runtime_config_capture_degraded: false,
        index_lease: None,
        indexing: Default::default(),
        daemon_url: None,
        grant_ai: None,
        index_scope: crate::config::ProjectIndexScope::Single,
    };
    let report = with_daemon(&daemon, || {
        sync_files_with_state(
            &context,
            &paths,
            &mut lifecycle(&qdrant, root.path()),
            |lifecycle, path| {
                let symbols = if path == bad_file {
                    &bad
                } else {
                    std::slice::from_ref(&good)
                };
                let output = lifecycle.sync_file_symbols(path, symbols)?;
                let keep: Vec<_> = symbols.iter().map(|symbol| symbol.id.clone()).collect();
                lifecycle.prune_file_points(path, &keep)?;
                Ok(ProjectionFileSyncOutcome::Synced {
                    symbols: output.symbols,
                })
            },
            ProjectionTarget::Vectors,
            None,
        )
    });
    let requests = daemon.finish();
    let mutations = qdrant.finish();
    assert_eq!(report.failed_files, 1, "{report:?}");
    assert_eq!(report.synced_files, 1, "{report:?}");
    assert_eq!(
        requests.len(),
        1,
        "the failing file must be preflighted before any embedding"
    );
    let error = report.error.expect("typed size failure");
    assert!(
        error.kind.starts_with("embedding_") && error.kind != "embedding_response",
        "{error:?}"
    );
    assert!(
        error.message.contains(bad_file) && error.message.contains("bytes"),
        "{error:?}"
    );
    assert!(
        mutations
            .iter()
            .all(|request| !body(request).contains(bad_file))
    );
    assert_eq!(qdrant_points(&mutations), [("vector_two".into(), 2.0)]);
    assert!(mutations.iter().any(
        |request| request.contains("/points/delete") && body(request).contains(&good.file_path)
    ));
}

#[test]
fn rebuild_splits_over_budget_batch_across_requests() {
    let daemon = MockHttp::start(daemon_response);
    let qdrant = MockHttp::start(qdrant_response);
    let root = tempfile::tempdir().expect("project root");
    let text = "é".repeat(LIMIT / 4);
    let symbols = [
        source_symbol(root.path(), "vector_one", &text),
        source_symbol(root.path(), "vector_two", &text),
    ];
    let mut lifecycle = lifecycle(&qdrant, root.path());
    let mut outcomes = Vec::new();
    let result = with_daemon(&daemon, || {
        lifecycle.rebuild_symbols(&symbols, &mut |_, outcome| outcomes.push(outcome))
    });
    let sizes: Vec<_> = daemon
        .finish()
        .iter()
        .map(|request| body(request).len())
        .collect();
    let mutations = qdrant.finish();
    assert!(
        sizes.len() >= 2 && sizes.iter().all(|&size| size <= LIMIT),
        "rebuild body sizes: {sizes:?}"
    );
    assert_eq!(result.expect("rebuild output").vectors_upserted, 2);
    assert_eq!(outcomes, [RebuiltSymbol::Upserted; 2]);
    assert_eq!(
        qdrant_points(&mutations),
        [("vector_one".into(), 1.0), ("vector_two".into(), 2.0)]
    );
}

#[test]
fn direct_embedding_batches_are_not_subject_to_the_daemon_budget() {
    let provider = MockHttp::start(|_, _| (200, json!({"data": [{"embedding": [1.0, 0.5]}]})));
    let backend = EmbeddingBackend::new(
        EmbeddingConfig {
            api_base: format!("{}/v1", provider.url()),
            model: MODEL.into(),
            api_key: None,
            query_prefix: None,
            timeout_seconds: 10,
        }
        .into(),
    )
    .expect("direct backend");
    let result = backend.embed_text_batch(&["x".repeat(LIMIT)]);
    let requests = provider.finish();
    assert_eq!(requests.len(), 1);
    assert!(body(&requests[0]).len() > LIMIT);
    assert_eq!(result.expect("direct embedding"), [[1.0, 0.5]]);
}
