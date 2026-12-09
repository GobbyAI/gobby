//! Node hook replay, delivery receipts and the node door's unreadable-body refusal.
//!
//! Rows 1-5 drive the HUB front door over an isolated run database. Python serves both node
//! routes today (`src/gobby/servers/routes/node_hooks.py:114-134`); the expected values come
//! from that file and from the receipt and effect code it calls:
//! `storage/hook_receipts.py:149-234`, `hooks/replay_decision.py:20-77,133-190` and
//! `hooks/receipt_effects.py:173-240`. The machine check runs before the body check
//! (`node_hooks.py:42-48,120-121,132-133`), and a caller with no node identity is admitted by
//! the auth layer and refused by the route (`servers/auth_service.py:356-365`).
//!
//! The Grok queue rows follow the HOOK-2 codec, which is not in this base:
//! `gobby_ingress::handlers::agent::grok_pending::acknowledge_variables` at 28d39003 removes
//! exactly the listed IDs from both queues and from the legacy delivery. Split page IDs are
//! `page:<UTF-8 byte length of base>:<base>:<n>:<total>`, as `grok_pending/paging.rs` on
//! 9f152125a5 builds them; only the final page carries message IDs and staged effects. The
//! red reads and writes the stored variables only, through SQL.
//!
//! The rows seed Python-shaped rows (D19). Each row asserts its own status and body, then
//! its effects. The tests skip when no test database URL is set.
//!
//! Row 6 drives the NODE front door: a hook body that is not JSON, or JSON nested past
//! serde_json's limit of 128, is refused with 422 before any relay, cwd observation or
//! ledger effect.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Method, Request, Response};
use gobby_core::admission::AgentClaims;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::selectable;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use serde_json::{Value, json};

use super::node_support::{NODE_KEY, NodeHome, fake_hub::FakeHub};

#[path = "hooks_node/seeded.rs"]
mod seeded;

use seeded::{grok_variables, hub, keys, paged_component, queue_ids, runtime, send};

const REPLAY: &str = "/api/nodes/hooks/replay";
const RECEIPTS: &str = "/api/nodes/receipts";
const HOOK_PATH: &str = "/api/hooks/execute";
const PEER: &str = "127.0.0.1:4100";
const HOST: &str = "127.0.0.1:60887";
/// Nothing listens here: a request the front door proxies gets its typed 503.
const BACKEND: &str = "127.0.0.1:9";
/// The browser registry's clock, inside the claims' lifetime below.
const NOW: f64 = 1_700_000_000.0;

const USER: &str = "6b000000-0000-4000-8000-000000000001";
const HUB_MACHINE: &str = "6b000000-0000-4000-8000-0000000000a1";
const NODE_MACHINE: &str = "6b000000-0000-4000-8000-0000000000a2";
const FOREIGN_MACHINE: &str = "6b000000-0000-4000-8000-0000000000a3";
const PROJECT: &str = "6b000000-0000-4000-8000-0000000000b1";
/// The Grok session on the calling node.
const NODE_SESSION: &str = "6b000000-0000-4000-8000-0000000000c1";
/// A session on the calling node that sends the piggybacked messages.
const SENDER_SESSION: &str = "6b000000-0000-4000-8000-0000000000c2";
/// A session on another node.
const FOREIGN_SESSION: &str = "6b000000-0000-4000-8000-0000000000c3";
const FIRST_MESSAGE: &str = "6b000000-0000-4000-8000-0000000000d1";
const SECOND_MESSAGE: &str = "6b000000-0000-4000-8000-0000000000d2";
const UNLISTED_MESSAGE: &str = "6b000000-0000-4000-8000-0000000000d3";
/// Prepared, generation 2: carried from the original envelope onto a second one.
const CARRIED_RECEIPT: &str = "6b000000-0000-4000-8000-0000000000e1";
/// Prepared, generation 1, one envelope.
const SINGLE_RECEIPT: &str = "6b000000-0000-4000-8000-0000000000e2";
/// Prepared, owned by the foreign node's session.
const FOREIGN_RECEIPT: &str = "6b000000-0000-4000-8000-0000000000e3";
/// Terminal-undelivered an hour ago, generation 1.
const TERMINAL_RECEIPT: &str = "6b000000-0000-4000-8000-0000000000e4";
/// Already acknowledged, generation 1, its message marks unfinished.
const ACKNOWLEDGED_RECEIPT: &str = "6b000000-0000-4000-8000-0000000000e5";
/// No row carries this id.
const UNKNOWN_RECEIPT: &str = "6b000000-0000-4000-8000-0000000000ef";

const ORIGINAL_ENVELOPE: &str = "n-1767225600000-receipt-original";
const CARRYING_ENVELOPE: &str = "n-1767225600000-receipt-carrying";
const SINGLE_ENVELOPE: &str = "n-1767225600000-receipt-single";
const LEGACY_ENVELOPE: &str = "n-1767225600000-legacy-delivery";

/// The base component the briefing queue holds split into three pages.
const PAGED_BASE: &str = "ctx:briefing-synthetic";
const SOLO: &str = "ctx:solo-synthetic";
const KEPT_TURN: &str = "turn:kept-synthetic";
const KEPT_STARTUP: &str = "startup:kept-synthetic";

fn page(number: usize, total: usize) -> String {
    format!("page:{}:{PAGED_BASE}:{number}:{total}", PAGED_BASE.len())
}

// ---------------------------------------------------------------------------------------
// The hub front door.

/// Resolves the node key to the calling node and the local key to the hub; counts lookups.
struct Keys {
    calls: AtomicUsize,
}

fn node_key() -> String {
    api_key_format::encode(&[11; 32])
}

fn local_key() -> String {
    api_key_format::encode(&[12; 32])
}

impl KeyResolver for Keys {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let machine = if key_hash == api_key_format::hash(&node_key()) {
            Some(NODE_MACHINE)
        } else if key_hash == api_key_format::hash(&local_key()) {
            Some(HUB_MACHINE)
        } else {
            None
        };
        let identity = machine.map(|machine| KeyIdentity {
            user_id: USER.into(),
            machine_id: machine.into(),
            key_id: "synthetic-key".into(),
        });
        Box::pin(async move { Ok(identity) })
    }
}

/// Every browser capability is live.
struct Live;

impl CapabilityLiveness for Live {
    fn is_live<'a>(&'a self, _claims: &'a AgentClaims) -> BoxFut<'a, bool> {
        Box::pin(async { true })
    }
}

fn browser_claims() -> AgentClaims {
    AgentClaims {
        kind: "agent_run".into(),
        session_id: NODE_SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: HUB_MACHINE.into(),
        agent_run_id: Some("synthetic-run".into()),
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    }
}

fn context(home: &Path, pool: Arc<Pool>) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.to_path_buf(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: ContextExtensions::new(),
    })
}

/// The hub's front door over `home` and the run database, with the hooks family Native. The
/// node routes are assumed to join the hooks family; with a registry, the front door owns the
/// browser cookie.
fn hub_door(
    home: &Path,
    pool: Arc<Pool>,
    keys: Arc<Keys>,
    browser: Option<&Arc<BrowserTestingRegistry>>,
) -> FrontDoor {
    let auth = Arc::new(
        AuthState::new(
            "synthetic-secret".into(),
            Some(keys as Arc<dyn KeyResolver>),
            home.join("bootstrap.yaml"),
        )
        .expect("auth state"),
    );
    let backend: SocketAddr = BACKEND.parse().expect("the backend address");
    let mut state = FrontDoorState::new(backend, BackendState::Down, auth);
    if let Some(registry) = browser {
        let liveness: Arc<dyn CapabilityLiveness> = Arc::new(Live);
        state =
            state.with_browser_testing(BrowserTestingOwner::Native, Arc::clone(registry), liveness);
    }
    state.context = Arc::new(context(home, pool));
    let families = selectable(None, home);
    let routes = BTreeMap::from([("hooks".to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(&families, &routes, &state);
    FrontDoor::new(state, table)
}

enum Caller<'a> {
    /// No credential at all.
    Anonymous,
    /// The calling node's machine key.
    Node,
    /// A key for the hub's own machine.
    Local,
    /// A confined browser session's cookie.
    Browser(&'a str),
}

fn post(path: &str, body: Vec<u8>, caller: &Caller<'_>) -> Request<Body> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .body(Body::from(body))
        .expect("a request");
    let headers = request.headers_mut();
    headers.insert("host", HeaderValue::from_static(HOST));
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    let bearer = |key: String| {
        HeaderValue::from_str(&format!("Bearer {key}")).expect("a bearer header")
    };
    match caller {
        Caller::Anonymous => {}
        Caller::Node => {
            headers.insert("authorization", bearer(node_key()));
        }
        Caller::Local => {
            headers.insert("authorization", bearer(local_key()));
        }
        Caller::Browser(token) => {
            headers.insert(
                "cookie",
                HeaderValue::from_str(&format!("gobby_session={token}")).expect("a cookie"),
            );
        }
    }
    request
}

fn bytes(body: &Value) -> Vec<u8> {
    serde_json::to_vec(body).expect("request bytes")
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

fn answer(status: u16, body: Value) -> Value {
    json!({"status": status, "body": body})
}

fn detail(status: u16, detail: &str) -> Value {
    answer(status, json!({"detail": detail}))
}

fn ack(receipt: &str, generation: i64) -> Value {
    json!({"v": 1, "op": "ack", "receipt_id": receipt, "delivery_generation": generation})
}

fn release(receipt: &str, generation: i64) -> Value {
    json!({"v": 1, "op": "release", "receipt_id": receipt, "delivery_generation": generation})
}

/// `node_hooks.py:68-72`: the typed empty no-op.
fn refused_ack() -> Value {
    answer(200, json!({"acknowledged": false, "carrying_envelope_ids": []}))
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
            "node hook rows differ:\n{}",
            self.mismatches.join("\n")
        );
    }
}

// ---------------------------------------------------------------------------------------
// Rows 1-5.

/// The replay and receipt wire for the calling node: the two replay dispositions that read no
/// hub state, a won ack with deduplicated carriers and its effects, a duplicate ack, and a
/// release.
#[test]
fn node_pair_replay_and_receipt_wire() {
    let Some(mut hub) = hub() else {
        return;
    };
    let runtime = runtime();
    let keys = keys();
    let door = runtime.block_on(async { hub.door(&keys, None) });
    let mut rows = Rows::default();

    // replay_decision.py:143-147: Codex model-request hooks are transcript-owned.
    let transcript_owned = json!({
        "v": 1,
        "envelope_id": "n-1767225600000-codex-model",
        "envelope": {"source": "codex", "hook_type": "PreModelRequest"},
        "age_seconds": 0.5,
        "processed": false,
        "live": false,
    });
    rows.check(
        "replay of a Codex model request",
        answer(200, json!({"disposition": "unlink", "detail": "transcript_owned"})),
        send(&runtime, &door, post(REPLAY, bytes(&transcript_owned), &Caller::Node)),
    );
    // replay_decision.py:148,159-160: an envelope below the response capability skips the
    // pending lookup, and a processed one is unlinked.
    let processed = json!({
        "v": 1,
        "envelope_id": "n-1767225600000-processed",
        "envelope": {"source": "claude", "hook_type": "Notification"},
        "age_seconds": 301.25,
        "processed": true,
        "live": false,
    });
    rows.check(
        "replay of a processed envelope",
        answer(200, json!({"disposition": "unlink", "detail": ""})),
        send(&runtime, &door, post(REPLAY, bytes(&processed), &Caller::Node)),
    );

    // node_hooks.py:85-97: the winner's carriers, original first, deduplicated.
    rows.check(
        "ack of the carried receipt",
        answer(
            200,
            json!({
                "acknowledged": true,
                "carrying_envelope_ids": [ORIGINAL_ENVELOPE, CARRYING_ENVELOPE],
            }),
        ),
        send(&runtime, &door, post(RECEIPTS, bytes(&ack(CARRIED_RECEIPT, 2)), &Caller::Node)),
    );
    rows.check(
        "carried receipt after its ack",
        json!(["acknowledged", 2]),
        hub.receipt(CARRIED_RECEIPT),
    );
    // The ack removes exactly the two listed pages and the solo component from both queues
    // and from the legacy delivery; the final page and the unlisted components stay. The
    // codec's ack is a retain-by-ID, so ordering between pages is not checked here. Clearing
    // the legacy delivery follows the codec; Python's acknowledge_context leaves
    // grok_pending_delivery untouched (grok_pending_context.py:607-622).
    let after_ack = hub.variables();
    rows.check(
        "Grok queues after the ack",
        json!({
            "briefing": [page(3, 3)],
            "turn_context": [KEPT_TURN],
            "delivery": [KEPT_STARTUP],
        }),
        queue_ids(&after_ack),
    );
    rows.check(
        "the final page keeps its message ids and staged effects",
        paged_component(3),
        after_ack["grok_pending_briefing"][0].clone(),
    );
    rows.check(
        "an unrelated variable survives the ack",
        json!("kept"),
        after_ack["synthetic_unrelated"].clone(),
    );
    // receipt_effects.py:173-190: the listed message is marked after the commit; the others
    // stay undelivered.
    rows.check(
        "messages delivered after the ack",
        json!([FIRST_MESSAGE]),
        hub.delivered(),
    );

    // A duplicate ack loses the CAS: the typed no-op, and nothing moves.
    let before = hub.snapshot();
    rows.check(
        "duplicate ack of the carried receipt",
        refused_ack(),
        send(&runtime, &door, post(RECEIPTS, bytes(&ack(CARRIED_RECEIPT, 2)), &Caller::Node)),
    );
    rows.check("state after the duplicate ack", before, hub.snapshot());

    // One envelope carried the single receipt, so its carriers deduplicate to one.
    rows.check(
        "ack of the single receipt",
        answer(
            200,
            json!({"acknowledged": true, "carrying_envelope_ids": [SINGLE_ENVELOPE]}),
        ),
        send(&runtime, &door, post(RECEIPTS, bytes(&ack(SINGLE_RECEIPT, 1)), &Caller::Node)),
    );
    rows.check(
        "messages delivered after the single ack",
        json!([FIRST_MESSAGE, SECOND_MESSAGE]),
        hub.delivered(),
    );

    // hook_receipts.py:197-214: release CASes prepared to released at its generation.
    rows.check(
        "release of the terminal receipt is a no-op",
        answer(200, json!({"released": false})),
        send(&runtime, &door, post(RECEIPTS, bytes(&release(TERMINAL_RECEIPT, 1)), &Caller::Node)),
    );
    rows.check(
        "terminal receipt after the refused release",
        json!(["terminal-undelivered", 1]),
        hub.receipt(TERMINAL_RECEIPT),
    );
    drop(door);
    rows.finish();
}

/// The CAS is per generation and machine, its effects commit with it, and a failed effect
/// rolls the acknowledgment back so the receipt stays claimable for redelivery.
#[test]
fn node_ack_is_generation_atomic_and_recoverable() {
    let Some(mut hub) = hub() else {
        return;
    };
    let runtime = runtime();
    let keys = keys();
    let door = runtime.block_on(async { hub.door(&keys, None) });
    let mut rows = Rows::default();

    // A stale generation, a foreign machine's receipt and an unknown receipt each get the
    // typed empty no-op (node_hooks.py:68-80, hook_receipts.py:149-171) and change nothing.
    let before = hub.snapshot();
    for (name, body) in [
        ("ack at a stale generation", ack(CARRIED_RECEIPT, 1)),
        ("ack at a future generation", ack(CARRIED_RECEIPT, 3)),
        ("ack of a foreign machine's receipt", ack(FOREIGN_RECEIPT, 1)),
        ("ack of an unknown receipt", ack(UNKNOWN_RECEIPT, 1)),
    ] {
        rows.check(
            name,
            refused_ack(),
            send(&runtime, &door, post(RECEIPTS, bytes(&body), &Caller::Node)),
        );
    }
    for (name, body) in [
        ("release at a stale generation", release(CARRIED_RECEIPT, 1)),
        ("release of a foreign machine's receipt", release(FOREIGN_RECEIPT, 1)),
        ("release of an unknown receipt", release(UNKNOWN_RECEIPT, 1)),
    ] {
        rows.check(
            name,
            answer(200, json!({"released": false})),
            send(&runtime, &door, post(RECEIPTS, bytes(&body), &Caller::Node)),
        );
    }
    rows.check("state after the no-op answers", before, hub.snapshot());

    // A failed queue codec aborts the transaction: the receipt stays prepared at its
    // generation, the queues and the messages are untouched, and the route answers 500. This
    // path is native-only, so the body is not pinned: Python's `_components` tolerates a
    // malformed queue (grok_pending_context.py:607-622). Lane D84 candidate.
    let malformed = json!({"synthetic": "not a queue"});
    hub.set_variable("grok_pending_briefing", &malformed);
    let before_failure = hub.snapshot();
    let failed = send(&runtime, &door, post(RECEIPTS, bytes(&ack(CARRIED_RECEIPT, 2)), &Caller::Node));
    rows.check(
        "status of an ack whose effects fail",
        json!(500),
        failed["status"].clone(),
    );
    rows.check("state after the failed ack", before_failure, hub.snapshot());

    // Recoverable: with the queue repaired, the same generation wins.
    hub.set_variable("grok_pending_briefing", &grok_variables()["grok_pending_briefing"]);
    rows.check(
        "ack after the repair",
        answer(
            200,
            json!({
                "acknowledged": true,
                "carrying_envelope_ids": [ORIGINAL_ENVELOPE, CARRYING_ENVELOPE],
            }),
        ),
        send(&runtime, &door, post(RECEIPTS, bytes(&ack(CARRIED_RECEIPT, 2)), &Caller::Node)),
    );
    rows.check(
        "carried receipt after the recovered ack",
        json!(["acknowledged", 2]),
        hub.receipt(CARRIED_RECEIPT),
    );

    // hook_receipts.py:162-166: a terminal-undelivered receipt inside the 24 h window is
    // still acknowledged at its generation.
    rows.check(
        "ack of the terminal receipt",
        answer(200, json!({"acknowledged": true, "carrying_envelope_ids": ["n-terminal"]})),
        send(&runtime, &door, post(RECEIPTS, bytes(&ack(TERMINAL_RECEIPT, 1)), &Caller::Node)),
    );

    // A release wins once, then the prepared single receipt is released at generation 1.
    rows.check(
        "release of the single receipt",
        answer(200, json!({"released": true})),
        send(&runtime, &door, post(RECEIPTS, bytes(&release(SINGLE_RECEIPT, 1)), &Caller::Node)),
    );
    rows.check(
        "single receipt after its release",
        json!(["released", 1]),
        hub.receipt(SINGLE_RECEIPT),
    );

    // An already-acknowledged generation loses the CAS: the typed no-op and no marks
    // (replay_decision.py:66-67 returns before apply_acknowledged_marks; node_hooks.py:85-94).
    // Finishing its carrier marks belongs to the drain (red 10).
    let before_duplicate = hub.snapshot();
    rows.check(
        "ack of an already-acknowledged receipt",
        refused_ack(),
        send(
            &runtime,
            &door,
            post(RECEIPTS, bytes(&ack(ACKNOWLEDGED_RECEIPT, 1)), &Caller::Node),
        ),
    );
    rows.check(
        "state after the already-acknowledged ack",
        before_duplicate,
        hub.snapshot(),
    );
    drop(door);
    rows.finish();
}

/// Identity is checked before the body, and the strict v1 body before any effect: every
/// refusal leaves the receipts, the variables and the messages as they were.
#[test]
fn node_identity_and_strict_body_refuse_before_effects() {
    let Some(mut hub) = hub() else {
        return;
    };
    let runtime = runtime();
    let keys = keys();
    let door = runtime.block_on(async { hub.door(&keys, None) });
    let mut rows = Rows::default();
    let before = hub.snapshot();

    let replay_ok = json!({
        "v": 1,
        "envelope_id": "n-1767225600000-strict",
        "envelope": {"source": "claude", "hook_type": "Notification"},
        "age_seconds": 1.0,
        "processed": true,
        "live": false,
    });
    let ack_ok = ack(CARRIED_RECEIPT, 2);
    let with = |base: &Value, key: &str, value: Value| {
        let mut body = base.clone();
        body[key] = value;
        bytes(&body)
    };
    let without = |base: &Value, key: &str| {
        let mut body = base.clone();
        body.as_object_mut().expect("an object").remove(key);
        bytes(&body)
    };

    for (route, good) in [(REPLAY, &replay_ok), (RECEIPTS, &ack_ok)] {
        // node_hooks.py:42-48: identity first, even before an unreadable body.
        rows.check(
            &format!("{route}: no node identity"),
            detail(403, "node_identity_required"),
            send(&runtime, &door, post(route, bytes(good), &Caller::Anonymous)),
        );
        rows.check(
            &format!("{route}: no node identity and an unreadable body"),
            detail(403, "node_identity_required"),
            send(&runtime, &door, post(route, b"{\"v\":1,".to_vec(), &Caller::Anonymous)),
        );
        rows.check(
            &format!("{route}: the hub's own machine"),
            detail(403, "machine_is_local"),
            send(&runtime, &door, post(route, bytes(good), &Caller::Local)),
        );
        // node_hooks.py:51-62.
        for (name, body, code) in [
            ("not JSON", b"{\"v\":1,".to_vec(), "invalid_body"),
            ("a JSON array", b"[1]".to_vec(), "invalid_body"),
            ("version 2", with(good, "v", json!(2)), "unsupported_version"),
            ("version as a string", with(good, "v", json!("1")), "invalid_body"),
            ("version as a boolean", with(good, "v", json!(true)), "invalid_body"),
            ("version as a float", with(good, "v", json!(1.0)), "invalid_body"),
            ("no version", without(good, "v"), "invalid_body"),
            ("an extra field", with(good, "synthetic_extra", json!(1)), "invalid_body"),
        ] {
            rows.check(
                &format!("{route}: {name}"),
                detail(422, code),
                send(&runtime, &door, post(route, body, &Caller::Node)),
            );
        }
    }
    // node_hooks.py:23-30: the replay model.
    for (name, body) in [
        ("negative age", with(&replay_ok, "age_seconds", json!(-1.0))),
        ("no envelope id", without(&replay_ok, "envelope_id")),
        ("envelope not an object", with(&replay_ok, "envelope", json!("synthetic"))),
        ("processed as a string", with(&replay_ok, "processed", json!("true"))),
        ("no live flag", without(&replay_ok, "live")),
    ] {
        rows.check(
            &format!("{REPLAY}: {name}"),
            detail(422, "invalid_body"),
            send(&runtime, &door, post(REPLAY, body, &Caller::Node)),
        );
    }
    // node_hooks.py:33-38: the receipt model.
    for (name, body) in [
        ("generation 0", with(&ack_ok, "delivery_generation", json!(0))),
        ("an unknown op", with(&ack_ok, "op", json!("synthetic"))),
        ("a receipt id that is not a UUID", with(&ack_ok, "receipt_id", json!("synthetic"))),
        ("no generation", without(&ack_ok, "delivery_generation")),
    ] {
        rows.check(
            &format!("{RECEIPTS}: {name}"),
            detail(422, "invalid_body"),
            send(&runtime, &door, post(RECEIPTS, body, &Caller::Node)),
        );
    }
    rows.check("state after every refusal", before, hub.snapshot());
    drop(door);
    rows.finish();
}

/// A confined browser session's POST and the effects it must not have. The shared
/// `browser_route_allowed` (`crates/gcore/src/admission/node.rs:206-215`) already refuses
/// every confined POST, so rows 4 and 5 are expected to pass at the red SHA: they are
/// characterizations that keep the refusal ahead of the new node routes.
fn confined_post(path: &str, body: &Value) {
    let Some(mut hub) = hub() else {
        return;
    };
    let runtime = runtime();
    let keys = keys();
    let registry = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW)));
    let token = registry.mint(USER, &browser_claims());
    let door = runtime.block_on(async { hub.door(&keys, Some(&registry)) });
    let mut rows = Rows::default();
    let before = hub.snapshot();
    rows.check(
        &format!("confined POST to {path}"),
        answer(
            403,
            json!({"error": "Request rejected", "code": "browser_authority_refused"}),
        ),
        send(&runtime, &door, post(path, bytes(body), &Caller::Browser(&token))),
    );
    rows.check("key lookups", json!(0), json!(keys.calls.load(Ordering::SeqCst)));
    rows.check("state after the refused POST", before, hub.snapshot());
    drop(door);
    rows.finish();
}

/// auth_service.py:302-320: the shared front door refuses the POST before any read or write.
#[test]
fn confined_node_replay_refused_at_door() {
    confined_post(
        REPLAY,
        &json!({
            "v": 1,
            "envelope_id": "n-1767225600000-confined",
            "envelope": {"source": "claude", "hook_type": "Notification"},
            "age_seconds": 1.0,
            "processed": true,
            "live": false,
        }),
    );
}

/// auth_service.py:302-320: a confined ack reaches no receipt, variable or message.
#[test]
fn confined_node_receipts_refused_at_door() {
    confined_post(RECEIPTS, &ack(CARRIED_RECEIPT, 2));
}

// ---------------------------------------------------------------------------------------
// Row 6: the node door.

const UNREADABLE_ENVELOPE: &str = "n-1767225600000-unreadable-body";

/// A body cut off mid-object. It names a cwd and the v1 capability first, so a lenient
/// parser would observe the cwd and claim the envelope.
const MALFORMED: &str = r#"{"response_capability":"hook-response.v1","input_data":{"cwd":"/synthetic/checkout"},"#;

/// An object holding 128 nested arrays: 129 levels, one past serde_json's limit
/// (`crates/ghook/tests/contract/unreadable_body.rs::nested_past_limit`).
fn nested_past_limit() -> String {
    format!(
        r#"{{"response_capability":"hook-response.v1","nested":{}{}}}"#,
        "[".repeat(128),
        "]".repeat(128)
    )
}

fn unreadable_post(body: String) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(HOOK_PATH)
        .header("authorization", format!("Bearer {NODE_KEY}"))
        .header("x-gobby-envelope-id", UNREADABLE_ENVELOPE)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .expect("a hook request")
}

/// The node door refuses an unreadable hook body with 422 before it relays, observes a cwd
/// or touches the ledger.
#[tokio::test]
async fn node_unreadable_body_refused_before_relay() -> anyhow::Result<()> {
    for (name, body) in [
        ("malformed", MALFORMED.to_owned()),
        ("nested past the limit", nested_past_limit()),
    ] {
        let hub = FakeHub::start().await?;
        let node = NodeHome::new(&hub)?;
        let answer = FrontDoor::node(node.node.clone(), false)
            .handle(unreadable_post(body), "127.0.0.1:12345".parse()?, false)
            .await;
        let observed = observe(answer).await;
        assert_eq!(
            observed,
            json!({"status": 422, "body": {"status": "refused", "code": "hook_body_unreadable"}}),
            "{name}: the node door's answer"
        );
        // A relayed unreadable body panics the fake hub's recorder before it records, so
        // this assertion alone cannot see a relay; the status above does. A cwd observation
        // would POST a checkout registration to the same hub.
        assert!(hub.requests().is_empty(), "{name}: the hub saw a request");
        let ledger = &node.node.hook_ledger;
        assert!(
            ledger.marker(UNREADABLE_ENVELOPE).await?.is_none(),
            "{name}: a ledger marker was written"
        );
        assert!(
            !ledger.is_processed(UNREADABLE_ENVELOPE).await?,
            "{name}: the envelope was processed"
        );
        hub.shutdown().await;
    }
    Ok(())
}
