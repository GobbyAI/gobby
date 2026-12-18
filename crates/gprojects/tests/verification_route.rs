//! `POST /api/projects/{project_id}/verification/refresh` through the Projects family and an
//! isolated hub, against the reply of Python's `gobby projects refresh-verification --json`.

use std::fs;
use std::future::ready;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Method, StatusCode, header};
use gobby_ai::AiState;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::TextGenerationService;
use gobby_core::admission::Caller;
use gobby_core::family::Extensions;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, ProxiedCheck, RouteFamily};
use gobby_projects::ProjectsFamily;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::attachment_upload::{
    Fixture, MACHINE, PROJECT, configured_limits, database, json_response, request,
};
use super::verification_refresh::SYSTEM_PROMPT;

const UNKNOWN: &str = "21000000-0000-4000-8000-0000000000f9";
const SENTINEL: &str = "00000000-0000-0000-0000-000000000000";
const SYNTHETIC: &str = "endpoint:synthetic-json/synthetic-json-model";
const FALLBACK: &str = "endpoint:synthetic-fallback/synthetic-fallback-model";
const NO_SERVICE: &str = "No text generation service is available.";
const REPLY_KEYS: [&str; 10] = [
    "project_path",
    "project_json",
    "changed",
    "written",
    "warnings",
    "ai",
    "before",
    "after",
    "diff",
    "candidates",
];
/// Python's `after` for the fixture checkout, in `STANDARD_SLOTS` order.
const AFTER_KEYS: [&str; 5] = ["unit_tests", "lint", "format", "build", "doc_tests"];
const FIXTURE_DIFF: &str = "--- current\n+++ refreshed\n@@ -1,3 +1,9 @@\n {\n-  \"verification\": {}\n+  \"verification\": {\n+    \"build\": \"cargo build\",\n+    \"doc_tests\": \"cargo test --doc\",\n+    \"format\": \"cargo fmt --check\",\n+    \"lint\": \"cargo clippy\",\n+    \"unit_tests\": \"cargo nextest run\"\n+  }\n }";

fn deterministic() -> Value {
    json!({
        "unit_tests": "cargo nextest run",
        "lint": "cargo clippy",
        "format": "cargo fmt --check",
        "build": "cargo build",
        "doc_tests": "cargo test --doc",
    })
}

/// Python's `candidates` for the fixture checkout, in generation order.
fn fixture_candidates() -> Value {
    let manifest = |name: &str, command: &str, confidence: f64, source: &str| {
        json!({
            "name": name,
            "slot": name,
            "command": command,
            "confidence": confidence,
            "source": source,
            "source_kind": "manifest",
            "rationale": format!("Detected {name} command from manifest evidence"),
            "custom": false,
        })
    };
    json!([
        manifest("build", "cargo build", 0.56, "Cargo.toml"),
        manifest("unit_tests", "cargo test", 0.56, "Cargo.toml"),
        manifest("doc_tests", "cargo test --doc", 0.56, "Cargo.toml"),
        manifest("format", "cargo fmt --check", 0.56, "Cargo.toml"),
        manifest("lint", "cargo clippy", 0.56, "Cargo.toml"),
        manifest("unit_tests", "cargo nextest run", 0.74, "nextest config"),
    ])
}

#[derive(Clone)]
enum Reply {
    Content(String),
    TransportFailure,
}

/// Scripted openai-compatible replies; once the script runs out, every send fails to connect.
struct ScriptedHost {
    replies: Vec<Reply>,
    requests: Mutex<Vec<HostRequest>>,
}

impl AiHost for ScriptedHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        let reply = {
            let mut requests = self.requests.lock().unwrap();
            let reply = self
                .replies
                .get(requests.len())
                .cloned()
                .unwrap_or(Reply::TransportFailure);
            requests.push(request);
            reply
        };
        Box::pin(ready(match reply {
            Reply::Content(content) => Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: json!({"choices": [{"message": {"content": content}}]})
                    .to_string()
                    .into(),
            }),
            Reply::TransportFailure => {
                Err(TransportError::Connect("synthetic connect failure".into()))
            }
        }))
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the fixture must never run a subprocess")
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
        panic!("the keyless fixture has no sealed value")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        Box::pin(async { Ok(None) })
    }
}

/// A text-generation service over two keyless synthetic endpoints and `replies`.
fn scripted(replies: Vec<Reply>) -> (Arc<TextGenerationService>, Arc<ScriptedHost>) {
    let document = serde_json::from_value(json!({
        "active_values": {
            "ai.generation.endpoints.synthetic-json.api_base": "http://127.0.0.1:9000/v1",
            "ai.generation.endpoints.synthetic-json.model": "synthetic-json-model",
            "ai.generation.endpoints.synthetic-json.protocol": "openai-compatible",
            "ai.generation.endpoints.synthetic-fallback.api_base": "http://127.0.0.1:9001/v1",
            "ai.generation.endpoints.synthetic-fallback.model": "synthetic-fallback-model",
            "ai.generation.endpoints.synthetic-fallback.protocol": "openai-compatible",
        },
        "active_bindings": {},
        "desired_values": {},
        "desired_bindings": {},
        "desired_overrides": {},
        "pending_restart_keys": [],
        "failed_live_keys": {},
    }))
    .unwrap();
    let config = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document,
        },
        "verification-refresh-fixture",
    )
    .unwrap();
    let (_, config) = watch::channel(Some(Arc::new(config)));
    let host = Arc::new(ScriptedHost {
        replies,
        requests: Mutex::new(Vec::new()),
    });
    let state = AiState::new(config, Arc::new(NoSecrets), host.clone());
    (Arc::new(TextGenerationService::new(state)), host)
}

fn content(reply: &Value) -> Reply {
    Reply::Content(reply.to_string())
}

fn command(command: &str, confidence: f64) -> Value {
    json!({
        "command": command,
        "confidence": confidence,
        "sources": ["Cargo.toml"],
        "rationale": "synthetic rationale",
    })
}

struct Route {
    family: ProjectsFamily,
    pool: Arc<Pool>,
    directory: tempfile::TempDir,
    _home: Fixture,
    _db: RunDatabase,
}

impl Route {
    async fn new(service: Option<Arc<TextGenerationService>>) -> Option<Self> {
        let (db, pool) = database().await?;
        let home = Fixture::new();
        let mut extensions = Extensions::new();
        if let Some(service) = service {
            extensions.insert_shared(service);
        }
        let family = home
            .start_with_extensions(configured_limits(), Arc::clone(&pool), extensions)
            .await;
        Some(Self {
            family,
            pool,
            directory: tempfile::tempdir().unwrap(),
            _home: home,
            _db: db,
        })
    }

    /// A Cargo checkout registered for `project` on this machine, with its marker.
    async fn checkout(&self, project: &str) -> PathBuf {
        let root = self.directory.path().canonicalize().unwrap().join(project);
        fs::create_dir_all(root.join(".gobby")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"verification-fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(root.join("nextest.toml"), "[profile.default]\n").unwrap();
        fs::write(
            marker(&root),
            json!({"id": project, "name": "Fixture", "tool_approvals": {"allow": ["kept"]}})
                .to_string(),
        )
        .unwrap();
        let path = root.to_str().unwrap();
        assert!(
            !path.contains('\''),
            "the temp root must be a plain SQL literal"
        );
        self.execute(&format!(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path)
             VALUES ('{MACHINE}', '{project}', '{path}')"
        ))
        .await;
        root
    }

    async fn execute(&self, statements: &str) {
        let client = self.pool.get().await.unwrap();
        client.batch_execute(statements).await.unwrap();
    }

    fn path(project: &str) -> String {
        format!("/api/projects/{project}/verification/refresh")
    }

    async fn post(&self, project: &str, body: Value) -> (StatusCode, Value) {
        let path = Self::path(project);
        let mut request = request(
            Method::POST,
            &path,
            Body::from(body.to_string()),
            Caller::BreakGlass,
        );
        request.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        let routes: &dyn RouteFamily<()> = &self.family;
        assert!(
            routes.route_claims().iter().any(|claim| claim.matches(
                request.method(),
                request.uri().path(),
                false
            )),
            "native Projects must claim POST {path}"
        );
        let response = routes
            .serve_claim(&(), SocketAddr::from(([127, 0, 0, 1], 0)), request)
            .await
            .expect_err("Projects must answer the refresh itself");
        json_response(response).await
    }
}

fn marker(root: &Path) -> PathBuf {
    root.join(".gobby/project.json")
}

fn read_marker(root: &Path) -> Value {
    serde_json::from_slice(&fs::read(marker(root)).unwrap()).unwrap()
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("expected an object: {value}"))
        .keys()
        .map(String::as_str)
        .collect()
}

fn conflict(status: StatusCode, body: &Value, kind: &str) {
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["detail"]["error"], kind, "{body}");
}

#[tokio::test]
async fn dry_run_matches_python() {
    let route = Route::new(None).await.expect("isolated test hub required");
    let root = route.checkout(PROJECT).await;
    let before = fs::read(marker(&root)).unwrap();

    let (status, body) = route.post(PROJECT, json!({"ai": "off"})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(keys(&body), REPLY_KEYS);
    assert_eq!(body["project_path"], root.to_str().unwrap());
    assert_eq!(body["project_json"], marker(&root).to_str().unwrap());
    assert_eq!(body["changed"], true);
    assert_eq!(body["written"], false);
    assert_eq!(body["warnings"], json!([]));
    assert_eq!(
        body["ai"],
        json!({"mode": "off", "used": false, "error": null, "rejected": []})
    );
    assert_eq!(keys(&body["ai"]), ["mode", "used", "error", "rejected"]);
    assert_eq!(body["before"], json!({}));
    assert_eq!(body["after"], deterministic());
    assert_eq!(keys(&body["after"]), AFTER_KEYS);
    assert_eq!(body["diff"], FIXTURE_DIFF);
    assert_eq!(body["candidates"], fixture_candidates());
    for candidate in body["candidates"].as_array().unwrap() {
        assert_eq!(
            keys(candidate),
            [
                "name",
                "slot",
                "command",
                "confidence",
                "source",
                "source_kind",
                "rationale",
                "custom"
            ]
        );
    }
    assert_eq!(
        fs::read(marker(&root)).unwrap(),
        before,
        "a dry run writes nothing"
    );
}

#[tokio::test]
async fn fix_writes_only_verification() {
    let route = Route::new(None).await.expect("isolated test hub required");
    let root = route.checkout(PROJECT).await;
    let mut expected = read_marker(&root);

    let (status, body) = route.post(PROJECT, json!({"ai": "off", "fix": true})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true);
    assert_eq!(body["written"], true);
    expected["verification"] = deterministic();
    let written = read_marker(&root);
    assert_eq!(written, expected);
    assert_eq!(keys(&written["verification"]), AFTER_KEYS);
    assert!(!root.join(".gobby/project.json.bak").exists());
}

#[tokio::test]
async fn rerun_is_up_to_date() {
    let route = Route::new(None).await.expect("isolated test hub required");
    let root = route.checkout(PROJECT).await;
    let (status, body) = route.post(PROJECT, json!({"ai": "off", "fix": true})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let written = fs::read(marker(&root)).unwrap();

    let (status, body) = route.post(PROJECT, json!({"ai": "off", "fix": true})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], false);
    assert_eq!(body["written"], false);
    assert_eq!(body["diff"], "");
    assert_eq!(body["before"], body["after"]);
    assert_eq!(fs::read(marker(&root)).unwrap(), written);
}

#[tokio::test]
async fn refusals_match_python_and_touch_nothing() {
    let route = Route::new(None).await.expect("isolated test hub required");

    let (status, body) = route.post(UNKNOWN, json!({"ai": "off", "fix": true})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = route.post(PROJECT, json!({"ai": "off", "fix": true})).await;
    conflict(status, &body, "CheckoutNotFoundError");

    route
        .execute(&format!(
            "INSERT INTO projects (id, name) VALUES ('{SENTINEL}', '_orphaned')
             ON CONFLICT (id) DO NOTHING"
        ))
        .await;
    let (status, body) = route
        .post(SENTINEL, json!({"ai": "off", "fix": true}))
        .await;
    conflict(status, &body, "CheckoutSentinelRejectedError");

    let root = route.checkout(PROJECT).await;
    let before = fs::read(marker(&root)).unwrap();
    route
        .execute(&format!(
            "UPDATE projects SET deleted_at = now() WHERE id = '{PROJECT}'"
        ))
        .await;
    let (status, body) = route.post(PROJECT, json!({"ai": "off", "fix": true})).await;
    conflict(status, &body, "SoftDeletedProjectRejectedError");
    assert_eq!(fs::read(marker(&root)).unwrap(), before);
}

#[tokio::test]
async fn body_is_validated_like_python() {
    let route = Route::new(None).await.expect("isolated test hub required");
    let root = route.checkout(PROJECT).await;
    let before = fs::read(marker(&root)).unwrap();

    for (body, kind, field) in [
        (json!({"fix": true, "bogus": 1}), "extra_forbidden", "bogus"),
        (
            json!({"fix": true, "ai": "sometimes"}),
            "literal_error",
            "ai",
        ),
    ] {
        let (status, reply) = route.post(PROJECT, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
        assert_eq!(reply["detail"][0]["type"], kind, "{reply}");
        assert_eq!(reply["detail"][0]["loc"], json!(["body", field]), "{reply}");
    }
    assert_eq!(fs::read(marker(&root)).unwrap(), before);
}

#[tokio::test]
async fn missing_marker_is_refused() {
    let route = Route::new(None).await.expect("isolated test hub required");
    let root = route.checkout(PROJECT).await;
    fs::remove_file(marker(&root)).unwrap();

    let (status, body) = route.post(PROJECT, json!({"ai": "off", "fix": true})).await;

    conflict(status, &body, "ProjectMarkerMissingError");
    assert_eq!(
        body["detail"]["message"],
        format!("No .gobby/project.json found in {}.", root.display())
    );
    assert!(!marker(&root).exists());
}

#[tokio::test]
async fn corrupt_marker_matches_python() {
    let route = Route::new(None).await.expect("isolated test hub required");
    let root = route.checkout(PROJECT).await;
    fs::write(marker(&root), b"{not json").unwrap();
    let backup = root.join(".gobby/project.json.bak");

    let (status, body) = route.post(PROJECT, json!({"ai": "off"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["changed"], true);
    assert_eq!(body["written"], false);
    let warning = body["warnings"][0].as_str().unwrap_or_default();
    assert!(
        warning.starts_with("Skipped structured evidence .gobby/project.json: invalid JSON (")
            && warning.ends_with(")."),
        "{body}"
    );
    assert_eq!(body["after"], deterministic());
    assert_eq!(fs::read(marker(&root)).unwrap(), b"{not json");
    assert!(!backup.exists());

    let (status, body) = route.post(PROJECT, json!({"ai": "off", "fix": true})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["written"], true);
    assert_eq!(fs::read(&backup).unwrap(), b"{not json");
    assert_eq!(read_marker(&root), json!({"verification": deterministic()}));
}

#[tokio::test]
async fn corrupt_marker_backup_ends_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let route = Route::new(None).await.expect("isolated test hub required");
    let root = route.checkout(PROJECT).await;
    fs::write(marker(&root), b"{not json").unwrap();
    let backup = root.join(".gobby/project.json.bak");
    fs::write(&backup, b"an older backup").unwrap();
    fs::set_permissions(&backup, fs::Permissions::from_mode(0o644)).unwrap();

    let (status, body) = route.post(PROJECT, json!({"ai": "off", "fix": true})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["written"], true);
    assert_eq!(fs::read(&backup).unwrap(), b"{not json");
    let mode = fs::metadata(&backup).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode, 0o600,
        "an existing permissive backup must end owner-only"
    );
}

#[tokio::test]
async fn foreign_marker_is_refused_before_synthesis() {
    const FOREIGN: &str = "21000000-0000-4000-8000-0000000000aa";
    let reply = json!({"commands": {"unit_tests": command("cargo test", 0.94)}});
    let (service, host) = scripted(vec![content(&reply)]);
    let route = Route::new(Some(service))
        .await
        .expect("isolated test hub required");
    // A stale registration: the checkout registered for PROJECT now holds another project.
    let root = route.checkout(PROJECT).await;
    fs::write(
        marker(&root),
        json!({"id": FOREIGN, "name": "Elsewhere"}).to_string(),
    )
    .unwrap();
    let before = fs::read(marker(&root)).unwrap();

    let (status, body) = route
        .post(
            PROJECT,
            json!({"ai": "on", "fix": true, "candidates": [SYNTHETIC]}),
        )
        .await;

    conflict(status, &body, "MarkerMismatchError");
    assert!(
        host.requests.lock().unwrap().is_empty(),
        "a foreign checkout's evidence must not reach synthesis"
    );
    assert_eq!(fs::read(marker(&root)).unwrap(), before);
}

#[tokio::test]
async fn unknown_numeric_key_keeps_a_string_location() {
    let route = Route::new(None).await.expect("isolated test hub required");
    route.checkout(PROJECT).await;

    let (status, reply) = route.post(PROJECT, json!({"fix": true, "0": 1})).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(reply["detail"][0]["type"], "extra_forbidden", "{reply}");
    assert_eq!(reply["detail"][0]["loc"], json!(["body", "0"]), "{reply}");
}

#[tokio::test]
async fn on_without_service_is_refused() {
    let route = Route::new(None).await.expect("isolated test hub required");
    let root = route.checkout(PROJECT).await;
    let before = fs::read(marker(&root)).unwrap();

    let (status, body) = route.post(PROJECT, json!({"ai": "on", "fix": true})).await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body, json!({"error": NO_SERVICE}));
    assert_eq!(fs::read(marker(&root)).unwrap(), before);
}

#[tokio::test]
async fn auto_without_service_falls_back() {
    let route = Route::new(None).await.expect("isolated test hub required");
    route.checkout(PROJECT).await;

    // `ai` defaults to `auto`, as the CLI's `--ai` does.
    let (status, body) = route.post(PROJECT, json!({})).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["ai"],
        json!({"mode": "auto", "used": false, "error": NO_SERVICE, "rejected": []})
    );
    assert_eq!(body["after"], deterministic());
    assert_eq!(body["written"], false);
}

#[tokio::test]
async fn auto_applies_accepted_and_reports_rejected() {
    let reply = json!({"commands": {
        "unit_tests": command("cargo test", 0.94),
        "lint": command("cargo clippy --fix", 0.9),
    }});
    let (service, host) = scripted(vec![content(&reply)]);
    let route = Route::new(Some(service))
        .await
        .expect("isolated test hub required");
    let root = route.checkout(PROJECT).await;

    let (status, body) = route
        .post(
            PROJECT,
            json!({"ai": "auto", "fix": true, "candidates": [SYNTHETIC]}),
        )
        .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["ai"],
        json!({
            "mode": "auto",
            "used": true,
            "error": null,
            "rejected": [
                {"name": "lint", "command": "cargo clippy --fix", "reason": "mutating validation command"},
            ],
        })
    );
    let mut after = deterministic();
    after["unit_tests"] = json!("cargo test");
    assert_eq!(body["after"], after);
    assert_eq!(keys(&body["after"]), AFTER_KEYS);
    assert_eq!(body["written"], true);
    assert_eq!(read_marker(&root)["verification"], after);
    assert_eq!(
        body["candidates"],
        fixture_candidates(),
        "accepted AI commands stay out of candidates"
    );
    assert_eq!(host.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn on_with_nothing_accepted_is_refused() {
    let reply = json!({"commands": {"unit_tests": command("cargo test --workspace", 0.98)}});
    let (service, _host) = scripted(vec![content(&reply)]);
    let route = Route::new(Some(service))
        .await
        .expect("isolated test hub required");
    let root = route.checkout(PROJECT).await;
    let before = fs::read(marker(&root)).unwrap();

    let (status, body) = route
        .post(
            PROJECT,
            json!({"ai": "on", "fix": true, "candidates": [SYNTHETIC]}),
        )
        .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        json!({"error": "AI verification synthesis returned no accepted commands."})
    );
    assert_eq!(fs::read(marker(&root)).unwrap(), before);
}

#[tokio::test]
async fn auto_generation_failure_falls_back() {
    let (service, host) = scripted(vec![Reply::TransportFailure]);
    let route = Route::new(Some(service))
        .await
        .expect("isolated test hub required");
    route.checkout(PROJECT).await;

    let (status, body) = route
        .post(PROJECT, json!({"ai": "auto", "candidates": [SYNTHETIC]}))
        .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ai"]["mode"], "auto");
    assert_eq!(body["ai"]["used"], false);
    // The service's failure text is its own; Python reports `str(exc)` the same way.
    assert!(
        body["ai"]["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty()),
        "{body}"
    );
    assert_eq!(body["ai"]["rejected"], json!([]));
    assert_eq!(body["after"], deterministic());
    assert!(!host.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn synthesis_request_carries_overrides() {
    let (service, host) = scripted(vec![content(&json!({"commands": {}}))]);
    let route = Route::new(Some(service))
        .await
        .expect("isolated test hub required");
    route.checkout(PROJECT).await;

    let (status, body) = route
        .post(
            PROJECT,
            json!({"ai": "auto", "profile": "feature_high", "candidates": [FALLBACK]}),
        )
        .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].url, "http://127.0.0.1:9001/v1/chat/completions",
        "the candidates override chooses the endpoint"
    );
    let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(sent["model"], "synthetic-fallback-model");
    assert_eq!(sent["messages"][0]["role"], "system");
    assert!(
        sent["messages"][0]["content"]
            .as_str()
            .is_some_and(|system| system.starts_with(SYSTEM_PROMPT)),
        "{sent}"
    );
    let prompt: Value =
        serde_json::from_str(sent["messages"][1]["content"].as_str().unwrap()).unwrap();
    assert_eq!(
        prompt["task"],
        "Select verification commands for .gobby/project.json."
    );
    assert_eq!(prompt["candidates"].as_array().map(Vec::len), Some(6));
}

#[tokio::test]
async fn compare_verifies_refresh_without_writing() {
    let route = Route::new(None).await.expect("isolated test hub required");
    let root = route.checkout(PROJECT).await;
    let payload = json!({"ai": "off", "fix": true});
    let (status, response) = route.post(PROJECT, payload.clone()).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let written = fs::read(marker(&root)).unwrap();

    let (parts, _) = request(
        Method::POST,
        &Route::path(PROJECT),
        Body::empty(),
        Caller::BreakGlass,
    )
    .into_parts();
    let routes: &dyn RouteFamily<()> = &route.family;
    let request_bytes = serde_json::to_vec(&payload).unwrap();
    let result = routes
        .check_proxied(
            &parts,
            &request_bytes,
            status,
            &serde_json::to_vec(&response).unwrap(),
        )
        .await;
    assert!(matches!(result, ProxiedCheck::Verified), "{result:?}");

    let mut wrong = response;
    wrong["after"]["unit_tests"] = json!("cargo test --workspace");
    let result = routes
        .check_proxied(
            &parts,
            &request_bytes,
            status,
            &serde_json::to_vec(&wrong).unwrap(),
        )
        .await;
    assert!(matches!(result, ProxiedCheck::Mismatch(_)), "{result:?}");
    assert_eq!(fs::read(marker(&root)).unwrap(), written);
}
