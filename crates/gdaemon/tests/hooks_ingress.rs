//! Hook ingress through the native front door.
//!
//! The expected values come from the recorded Python corpus in `tests/contracts/hooks`.
//! `execute_markers` rows are parity rows. `corrected_outcomes` rows carry the D18 native
//! refusal under `native`. Each row asserts its own status and body. The rows that resolve
//! before any adapter runs come first; the rows that reach the Claude or Codex adapter over
//! a run database follow (red 2b-door). Rows Python recorded over a synthetic adapter wait
//! for the scripted dispatch port (red 2b-seam).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Request, Response};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::hook_ledger::Ledger;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::selectable;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const HOOK_PATH: &str = "/api/hooks/execute";
const ENVELOPE_HEADER: &str = "x-gobby-envelope-id";
const PEER: &str = "127.0.0.1:4100";
const HOST: &str = "127.0.0.1:60887";
/// The backend the proxy would reach; nothing listens there.
const BACKEND: &str = "127.0.0.1:9";
const HUB_MACHINE_ID: &str = "7a1e2b3c-4d5e-4f60-8172-839405162738";
const REMOTE_MACHINE_ID: &str = "c3d4e5f6-0718-4293-a4b5-c6d7e8f90a1b";
const NON_UUID_MACHINE_ID: &str = "synthetic-remote-machine";

fn corpus_rows(kind: &str) -> Value {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/hooks");
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(root.join("manifest.json")).expect("the hook ingress manifest"),
    )
    .expect("manifest JSON");
    for name in manifest["cases"].as_array().expect("manifest cases") {
        let path = root.join(name.as_str().expect("a case path"));
        let case: Value =
            serde_json::from_slice(&std::fs::read(&path).expect("a case file")).expect("case JSON");
        if case["kind"] == kind {
            return case["rows"].clone();
        }
    }
    panic!("the manifest lists no {kind} case");
}

/// Resolves one synthetic key to one remote machine and counts every lookup.
struct RemoteKey {
    known_hash: String,
    machine_id: String,
    calls: AtomicUsize,
}

impl KeyResolver for RemoteKey {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let identity = (key_hash == self.known_hash).then(|| KeyIdentity {
            user_id: "synthetic-user".into(),
            machine_id: self.machine_id.clone(),
            key_id: "synthetic-key".into(),
        });
        Box::pin(async move { Ok(identity) })
    }
}

fn known_key() -> String {
    api_key_format::encode(&[7; 32])
}

fn context(home: &Path, serve_pool: Option<Arc<Pool>>) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool,
        config,
        home: home.to_path_buf(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: ContextExtensions::new(),
    })
}

/// The front door with the hooks family routed Native over `home`.
fn door(home: &Path, resolver: Arc<RemoteKey>) -> FrontDoor {
    pooled_door(home, resolver, None)
}

/// The hooks-Native door whose context carries `serve_pool`.
fn pooled_door(home: &Path, resolver: Arc<RemoteKey>, serve_pool: Option<Arc<Pool>>) -> FrontDoor {
    let auth = Arc::new(
        AuthState::new(
            "synthetic-secret".into(),
            Some(resolver as Arc<dyn KeyResolver>),
            home.join("bootstrap.yaml"),
        )
        .expect("auth state"),
    );
    let backend: SocketAddr = BACKEND.parse().expect("the backend address");
    let mut state = FrontDoorState::new(backend, BackendState::Down, auth);
    state.context = Arc::new(context(home, serve_pool));
    let families = selectable(None, home);
    let routes = BTreeMap::from([("hooks".to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(&families, &routes, &state);
    FrontDoor::new(state, table)
}

struct Home {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Home {
    fn new(hub_machine: Option<&str>) -> Self {
        let dir = tempfile::tempdir().expect("a temporary home");
        let path = dir.path().to_path_buf();
        std::fs::create_dir_all(path.join("hooks/inbox/processed")).expect("the inbox");
        if let Some(machine) = hub_machine {
            std::fs::write(path.join("machine_id"), machine).expect("the hub machine id");
        }
        Self { _dir: dir, path }
    }

    fn ledger(&self) -> Ledger {
        Ledger::new(self.path.join("hooks/inbox"))
    }

    fn marker_path(&self, envelope_id: &str) -> PathBuf {
        let digest = Sha256::digest(envelope_id.as_bytes());
        let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        self.path.join(format!("hooks/inbox/processed/{name}.json"))
    }
}

fn envelope(machine_id: &str, hook_type: Value) -> Value {
    json!({
        "schema_version": 1,
        "enqueued_at": "2026-01-01T00:00:00Z",
        "critical": false,
        "response_capability": "hook-response.v1",
        "hook_type": hook_type,
        "source": "claude",
        "input_data": {"machine_id": machine_id, "message": "synthetic ingress fixture"},
    })
}

fn hook_post(envelope_id: &str, body: &Value, bearer: Option<&str>) -> Request<Body> {
    let mut request = Request::post(HOOK_PATH)
        .body(Body::from(
            serde_json::to_vec(body).expect("envelope bytes"),
        ))
        .expect("a hook request");
    let headers = request.headers_mut();
    headers.insert("host", HeaderValue::from_static(HOST));
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert(
        ENVELOPE_HEADER,
        HeaderValue::from_str(envelope_id).expect("an envelope header"),
    );
    if let Some(key) = bearer {
        headers.insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {key}")).expect("a bearer header"),
        );
    }
    request
}

async fn observe(response: Response<Body>) -> Value {
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("the response body");
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    json!({"status": status, "body": body})
}

fn expected(row: &Value) -> Value {
    json!({"status": row["status"], "body": row["body"]})
}

/// Collects every row's outcome so one run reports each mismatch against its own row.
#[derive(Default)]
struct Rows {
    mismatches: Vec<String>,
}

impl Rows {
    fn check(&mut self, name: &str, want: Value, got: Value) {
        if want != got {
            self.mismatches
                .push(format!("{name}: expected {want} observed {got}"));
        }
    }

    fn finish(self) {
        assert!(
            self.mismatches.is_empty(),
            "hook ingress rows differ:\n{}",
            self.mismatches.join("\n")
        );
    }
}

fn unkeyed_resolver() -> Arc<RemoteKey> {
    Arc::new(RemoteKey {
        known_hash: api_key_format::hash(&known_key()),
        machine_id: REMOTE_MACHINE_ID.into(),
        calls: AtomicUsize::new(0),
    })
}

#[tokio::test]
async fn ingress_sequences_replay() {
    let markers = corpus_rows("execute_markers");
    let corrected = corpus_rows("corrected_outcomes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let ledger = home.ledger();
    let processing = "n-1767225600000-fixture-processing";
    let malformed = "n-1767225600000-fixture-malformed";
    let response_less = "n-1767225600000-fixture-response-less";
    let terminal = "n-1767225600000-fixture-terminal";
    let stop = "n-1767225600000-fixture-stop-fresh";
    ledger
        .claim(processing)
        .await
        .expect("the processing claim")
        .expect("a fresh claim");
    std::fs::write(home.marker_path(malformed), "{}").expect("the malformed marker");
    ledger
        .mark_processed(response_less, None, Some("Notification"))
        .await
        .expect("the response-less marker");
    ledger
        .mark_processed(
            terminal,
            Some(json!({"continue": true})),
            Some("Notification"),
        )
        .await
        .expect("the terminal marker");
    ledger
        .mark_processed(
            stop,
            Some(json!({"decision": "block", "reason": "synthetic stop hold"})),
            Some("Stop"),
        )
        .await
        .expect("the fresh STOP marker");

    let door = door(&home.path, unkeyed_resolver());
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let mut rows = Rows::default();
    for (name, envelope_id, machine, hook_type) in [
        (
            "machine_mismatch",
            "n-1767225600000-fixture-machine",
            "fixture-foreign-machine",
            "Notification",
        ),
        ("processing", processing, HUB_MACHINE_ID, "Notification"),
        (
            "malformed_marker",
            malformed,
            HUB_MACHINE_ID,
            "Notification",
        ),
        (
            "processed_without_response",
            response_less,
            HUB_MACHINE_ID,
            "Notification",
        ),
        (
            "duplicate_terminal_response",
            terminal,
            HUB_MACHINE_ID,
            "Notification",
        ),
        ("stop_fresh", stop, HUB_MACHINE_ID, "Stop"),
    ] {
        let body = envelope(machine, json!(hook_type));
        let response = door
            .handle(hook_post(envelope_id, &body, None), peer, false)
            .await;
        rows.check(name, expected(&markers[name]), observe(response).await);
    }
    let body = envelope(HUB_MACHINE_ID, json!(5));
    let response = door
        .handle(
            hook_post("n-1767225600000-fixture-hook-type", &body, None),
            peer,
            false,
        )
        .await;
    rows.check(
        "non_string_hook_type",
        expected(&corrected["non_string_hook_type"]["native"]),
        observe(response).await,
    );
    rows.finish();
}

#[tokio::test]
async fn delivery_origin_and_unavailable_checkout() {
    let corrected = corpus_rows("corrected_outcomes");
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let mut rows = Rows::default();
    for (name, hub_machine, remote) in [
        ("hub_machine_missing", None, REMOTE_MACHINE_ID),
        (
            "remote_machine_not_uuid",
            Some(HUB_MACHINE_ID),
            NON_UUID_MACHINE_ID,
        ),
    ] {
        let home = Home::new(hub_machine);
        let resolver = Arc::new(RemoteKey {
            known_hash: api_key_format::hash(&known_key()),
            machine_id: remote.into(),
            calls: AtomicUsize::new(0),
        });
        let door = door(&home.path, Arc::clone(&resolver));
        let body = envelope(remote, json!("Notification"));
        let envelope_id = format!("n-1767225600000-fixture-{name}");
        let response = door
            .handle(
                hook_post(&envelope_id, &body, Some(&known_key())),
                peer,
                false,
            )
            .await;
        rows.check(
            name,
            expected(&corrected[name]["native"]),
            observe(response).await,
        );
        assert!(
            resolver.calls.load(Ordering::SeqCst) >= 1,
            "{name}: the front door resolved the key"
        );
    }
    rows.finish();
}

/// Harness control: the hook POST passes front-door authentication with and without a key.
#[tokio::test]
async fn hook_posts_pass_front_door_authentication() {
    let home = Home::new(Some(HUB_MACHINE_ID));
    let resolver = unkeyed_resolver();
    let door = door(&home.path, Arc::clone(&resolver));
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    for (envelope_id, bearer) in [
        ("n-1767225600000-fixture-control-local", None),
        ("n-1767225600000-fixture-control-keyed", Some(known_key())),
    ] {
        let body = envelope(HUB_MACHINE_ID, json!("Notification"));
        let response = door
            .handle(
                hook_post(envelope_id, &body, bearer.as_deref()),
                peer,
                false,
            )
            .await;
        let status = response.status().as_u16();
        assert!(
            status != 401 && status != 404,
            "{envelope_id}: the front door refused the hook POST with {status}"
        );
    }
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1, "one keyed lookup");
}

// Red 2b-door: rows that reach the adapter, observed black-box through the door with hooks
// Native. Python recorded them over a real hook manager, the Claude or Codex adapter and a
// cloned hub database (`tests/contracts/test_hook_ingress_sequences.py`). The Droid, Grok, AGY
// and Git parts of the five-CLI decisions wait for their adapters (docs/port/plan-drift.md).

const PROJECT_ID: &str = "5d0c0e4e-1f2a-4b3c-8d4e-5f6a7b8c9d0e";
const PROJECT_NAME: &str = "synthetic-app";
const USER_ID: &str = "8b1e2b3c-4d5e-4f60-8172-839405162738";
const SESSION_ID: &str = "3f2b1c0d-9e8f-4a7b-8c6d-5e4f3a2b1c0d";
const CODEX_SESSION_ID: &str = "019a8c2e-4b5d-7e6f-8a9b-0c1d2e3f4a5b";

/// The recorder's denial rule: a Bash `rm -rf` before a tool runs.
fn denial_rule() -> Value {
    json!({
        "event": "before_tool",
        "effects": [{
            "type": "block",
            "tools": ["Bash"],
            "command_pattern": "\\brm\\s+-rf\\b",
            "reason": "Recursive removal is not allowed here.",
        }],
    })
}

/// The recorder's context rule, injected on a prompt.
fn context_rule() -> Value {
    json!({
        "event": "before_agent",
        "effects": [{"type": "inject_context", "template": "synthetic ingress context"}],
    })
}

/// Seeds the recorder's user, hub machine and the two synthetic rules.
fn seed_rule_hub(url: &str) {
    let mut client = connect_readwrite_without_grant(url).expect("connect the run database");
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1::text::uuid, 'corpus@example.invalid', 'synthetic-corpus', 'unused')",
            &[&USER_ID],
        )
        .expect("insert the user");
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
            &[&HUB_MACHINE_ID, &USER_ID],
        )
        .expect("insert the hub machine");
    for (name, body) in [
        ("synthetic-ingress-deny-recursive-remove", denial_rule()),
        ("synthetic-ingress-prompt-context", context_rule()),
    ] {
        client
            .execute(
                "INSERT INTO rule_definitions (id, name, priority, definition_json, enabled, tags) \
                 VALUES (gen_random_uuid(), $1, 10, $2::text::jsonb, true, '[\"default\"]'::jsonb)",
                &[&name, &body.to_string()],
            )
            .expect("insert a synthetic rule");
    }
}

fn run_pool(url: &str) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            url,
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-hooks-ingress-test".into(),
                acquire_timeout: std::time::Duration::from_secs(5),
            },
        )
        .expect("a run database pool"),
    )
}

/// A checkout carrying the synthetic project's marker file, as the recorder builds it.
fn checkout() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("a temporary checkout");
    let root = dir
        .path()
        .canonicalize()
        .expect("the canonical checkout")
        .join("app");
    std::fs::create_dir_all(root.join(".gobby")).expect("the project directory");
    std::fs::write(
        root.join(".gobby/project.json"),
        json!({"id": PROJECT_ID, "name": PROJECT_NAME}).to_string(),
    )
    .expect("the project marker");
    let root = root.to_str().expect("a UTF-8 checkout path").to_owned();
    (dir, root)
}

fn claude_payload(project: &str, event: &str, fields: Value) -> Value {
    let mut payload = json!({
        "hook_event_name": event,
        "session_id": SESSION_ID,
        "transcript_path": format!("{project}/.provider/{SESSION_ID}.jsonl"),
        "cwd": project,
        "machine_id": HUB_MACHINE_ID,
        "permission_mode": "default",
    });
    merge(&mut payload, fields);
    payload
}

fn codex_payload(project: &str, event: &str, fields: Value) -> Value {
    let mut payload = json!({
        "hook_event_name": event,
        "session_id": CODEX_SESSION_ID,
        "turn_id": "turn-1",
        "transcript_path": format!("{project}/.provider/rollout-{CODEX_SESSION_ID}.jsonl"),
        "cwd": project,
        "model": "gpt-5-codex",
        "machine_id": HUB_MACHINE_ID,
    });
    merge(&mut payload, fields);
    payload
}

fn merge(payload: &mut Value, fields: Value) {
    let Value::Object(fields) = fields else {
        panic!("payload fields must be an object");
    };
    payload
        .as_object_mut()
        .expect("a payload object")
        .extend(fields);
}

fn delivery(source: &str, hook_type: &str, input_data: Value) -> Value {
    json!({
        "schema_version": 1,
        "enqueued_at": "2026-01-01T00:00:00Z",
        "critical": false,
        "response_capability": "hook-response.v1",
        "hook_type": hook_type,
        "source": source,
        "input_data": input_data,
    })
}

/// The platform session id is minted per run; the recorder scrubs it to `<session>`.
fn scrub_session(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(scrub_session_text(&text)),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key, scrub_session(item)))
                .collect(),
        ),
        other => other,
    }
}

fn scrub_session_text(text: &str) -> String {
    const MARK: &str = "Gobby Session ID: ";
    let Some(start) = text.find(MARK) else {
        return text.to_owned();
    };
    let after = &text[start + MARK.len()..];
    let Some(open) = after.find(" (") else {
        return text.to_owned();
    };
    let id_start = start + MARK.len() + open + 2;
    let id_end = id_start + 36;
    if text.get(id_end..id_end + 1) != Some(")") {
        return text.to_owned();
    }
    format!("{}<session>{}", &text[..id_start], &text[id_end..])
}

/// The rule pass renders one synthetic denial for each CLI whose adapter has landed: the
/// Claude row `denial` and the Codex row `codex_denial`, each after its CLI's SessionStart.
/// Hub-backed: without DATABASE_URL naming the isolated test hub it prints a skip line.
#[test]
fn five_cli_decisions_and_git_exit_codes() {
    let Some(run) = crate::fixture_database::ready_database() else {
        return;
    };
    seed_rule_hub(run.url());
    let rules = corpus_rows("rule_outcomes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let (_checkout, project) = checkout();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let door = pooled_door(&home.path, unkeyed_resolver(), Some(run_pool(run.url())));
        let peer: SocketAddr = PEER.parse().expect("the peer address");
        let mut rows = Rows::default();
        let deliver = async |envelope_id: &str, body: Value| {
            let response = door
                .handle(hook_post(envelope_id, &body, None), peer, false)
                .await;
            let mut observed = observe(response).await;
            observed["body"] = scrub_session(observed["body"].take());
            observed
        };
        let claude_start = deliver(
            "n-1767225600000-fixture-session-start",
            delivery(
                "claude",
                "session-start",
                claude_payload(&project, "SessionStart", json!({"source": "startup"})),
            ),
        )
        .await;
        rows.check(
            "claude_session_start_status",
            json!(200),
            claude_start["status"].clone(),
        );
        // The recorder's prompt delivery precedes the denial; its context row is held.
        deliver(
            "n-1767225600000-fixture-rule-context",
            delivery(
                "claude",
                "user-prompt-submit",
                claude_payload(
                    &project,
                    "UserPromptSubmit",
                    json!({"prompt": "Summarise the open tasks in this project."}),
                ),
            ),
        )
        .await;
        let denial = deliver(
            "n-1767225600000-fixture-rule-denial",
            delivery(
                "claude",
                "pre-tool-use",
                claude_payload(
                    &project,
                    "PreToolUse",
                    json!({
                        "tool_name": "Bash",
                        "tool_input": {"command": "rm -rf build"},
                        "tool_use_id": "toolu_ingress_denial",
                    }),
                ),
            ),
        )
        .await;
        rows.check("denial", expected(&rules["denial"]), denial);
        let codex_start = deliver(
            "n-1767225600000-fixture-codex-session-start",
            delivery(
                "codex",
                "SessionStart",
                codex_payload(&project, "SessionStart", json!({"source": "startup"})),
            ),
        )
        .await;
        rows.check(
            "codex_session_start_status",
            json!(200),
            codex_start["status"].clone(),
        );
        let codex_denial = deliver(
            "n-1767225600000-fixture-rule-codex-denial",
            delivery(
                "codex",
                "PreToolUse",
                codex_payload(
                    &project,
                    "PreToolUse",
                    json!({
                        "tool_name": "Bash",
                        "tool_input": {"command": "rm -rf build"},
                        "tool_use_id": "call_ingress_denial",
                    }),
                ),
            ),
        )
        .await;
        rows.check(
            "codex_denial",
            expected(&rules["codex_denial"]),
            codex_denial,
        );
        rows.finish();
    });
}

/// With no serve pool the hook manager has nothing to run on, and the door answers as
/// Python's route does without a manager: 503 `HookManager not initialized`.
#[tokio::test]
async fn absent_manager_answers_retry_unavailable() {
    let retry = corpus_rows("retry_classes");
    let home = Home::new(Some(HUB_MACHINE_ID));
    let door = door(&home.path, unkeyed_resolver());
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let body = envelope(HUB_MACHINE_ID, json!("Notification"));
    let response = door
        .handle(
            hook_post("n-1767225600000-fixture-manager-unavailable", &body, None),
            peer,
            false,
        )
        .await;
    let mut rows = Rows::default();
    rows.check(
        "manager_unavailable",
        expected(&retry["manager_unavailable"]),
        observe(response).await,
    );
    rows.finish();
}
