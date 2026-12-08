//! Hook ingress through the native front door: the rows that resolve before any adapter runs.
//!
//! The expected values come from the recorded Python corpus in `tests/contracts/hooks`.
//! `execute_markers` rows are parity rows. `corrected_outcomes` rows carry the D18 native
//! refusal under `native`. Each row asserts its own status and body. Rows that reach an
//! adapter are written against the adapter owners' exports (red 2b).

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

fn context(home: &Path) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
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
    state.context = Arc::new(context(home));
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
