//! The hub's node replay decision, called directly while its route stays unregistered.
//!
//! Python serves `POST /api/nodes/hooks/replay` today
//! (`src/gobby/servers/routes/node_hooks.py:23-62,113-127`). The expected values come from that
//! file and from `src/gobby/hooks/replay_decision.py:114-190`,
//! `src/gobby/hooks/replay_fence.py:31-99`, `src/gobby/hooks/grok_pending_context.py:758-805`
//! and `src/gobby/storage/hook_receipts.py:310-330`. The node's identity is the machine of the
//! API key the front door resolved, so the handler takes it as an argument; the hub's own
//! machine is an argument too. Identity is refused before the body is read, and both refusals
//! come before any read.
//!
//! One native difference is pinned here and in the record: a pending-delivery lookup that
//! fails retains the envelope, with no fallback to the processed, live or fence decisions.
//! The rows seed Python-shaped rows (D19) and skip when no test database URL is set.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_ingress::node_hooks::replay;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use uuid::Uuid;

const USER: &str = "00000000-0000-4000-8000-00000000e001";
const HUB: &str = "00000000-0000-4000-8000-00000000e101";
const NODE: &str = "00000000-0000-4000-8000-00000000e102";
const FOREIGN: &str = "00000000-0000-4000-8000-00000000e103";
const PROJECT: &str = "00000000-0000-4000-8000-00000000e201";
/// A Grok session on the node whose stored delivery carries `CARRIER`.
const GROK: &str = "00000000-0000-4000-8000-00000000e301";
/// A Grok session on the node whose stored delivery cannot be decoded.
const GROK_UNREADABLE: &str = "00000000-0000-4000-8000-00000000e302";
/// A Grok session on another node, carrying `CARRIER` too.
const GROK_FOREIGN: &str = "00000000-0000-4000-8000-00000000e303";
/// A Claude session on the node whose latest turn started at `TURN_START`.
const CLAUDE: &str = "00000000-0000-4000-8000-00000000e304";
/// A Claude session on the node that has expired.
const EXPIRED: &str = "00000000-0000-4000-8000-00000000e305";
/// Another machine's session, added by the rows that need it.
const COLLIDING: &str = "00000000-0000-4000-8000-00000000e306";
const COLLIDING_PROJECT: &str = "00000000-0000-4000-8000-00000000e202";
const CARRIER: &str = "n-1767225600000-carrier";
const BELOW: &str = "n-1767225600000-below-floor";
const TURN_START: &str = "2026-01-02T00:00:00+00:00";
const RECEIPT_NODE: &str = "00000000-0000-4000-8000-00000000e401";
const RECEIPT_FOREIGN: &str = "00000000-0000-4000-8000-00000000e402";
const RECEIPT_ACKNOWLEDGED: &str = "00000000-0000-4000-8000-00000000e403";
const CAPABILITY: &str = "hook-response.v1";
const BELOW_FLOOR_DETAIL: &str = "request-carried response_capability is below hook-response.v1";

/// An isolated run database seeded with the rows below, and the handler's pool. Fields drop
/// in order, so the pool closes before the run database is torn down.
struct Hub {
    pool: Arc<Pool>,
    client: postgres::Client,
    _run: RunDatabase,
}

fn uuid(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("a fixture UUID")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a runtime")
}

fn hub() -> Option<Hub> {
    let run = crate::fixture_database::ready_database()?;
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    let pool = Arc::new(
        Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-hooks-replay-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a pool"),
    );
    let delivery = json!({
        "envelope_id": CARRIER,
        "components": [{"id": "synthetic-component", "text": "synthetic", "message_ids": []}],
    })
    .to_string();
    let lifecycle = json!({"turn_lifecycle": {"started_at": TURN_START}}).to_string();
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{USER}', 'hooks-replay@example.test', 'Synthetic', 'synthetic'); \
             INSERT INTO machines (id, hostname, owner_user_id) VALUES \
                 ('{HUB}', 'synthetic-hub', '{USER}'), \
                 ('{NODE}', 'synthetic-node', '{USER}'), \
                 ('{FOREIGN}', 'synthetic-foreign', '{USER}'); \
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'hooks-replay-synthetic'); \
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                                   seq_num) VALUES \
                 ('{GROK}', 'ext-grok', '{NODE}', 'grok', '{PROJECT}', 'active', 1), \
                 ('{GROK_UNREADABLE}', 'ext-grok-unreadable', '{NODE}', 'grok', '{PROJECT}', \
                  'active', 2), \
                 ('{GROK_FOREIGN}', 'ext-grok-foreign', '{FOREIGN}', 'grok', '{PROJECT}', \
                  'active', 3), \
                 ('{CLAUDE}', 'ext-claude', '{NODE}', 'claude', '{PROJECT}', 'active', 4), \
                 ('{EXPIRED}', 'ext-expired', '{NODE}', 'claude', '{PROJECT}', 'expired', 5); \
             INSERT INTO session_variables (session_id, variables) VALUES \
                 ('{GROK}', jsonb_build_object('grok_pending_delivery', '{delivery}'::jsonb)), \
                 ('{GROK_UNREADABLE}', \
                  jsonb_build_object('grok_pending_delivery', 'synthetic-unreadable')), \
                 ('{GROK_FOREIGN}', \
                  jsonb_build_object('grok_pending_delivery', '{delivery}'::jsonb)); \
             INSERT INTO attention_states (entry_id, session_id, attention_id, payload) VALUES \
                 ('session:{CLAUDE}', '{CLAUDE}', 'session:{CLAUDE}', '{lifecycle}'::jsonb); \
             INSERT INTO hook_receipt_effects (receipt_id, original_envelope_id, \
                 current_envelope_id, session_id, delivery_generation, state) VALUES \
                 ('{RECEIPT_NODE}', '{BELOW}', '{BELOW}', '{CLAUDE}', 1, 'prepared'), \
                 ('{RECEIPT_FOREIGN}', '{BELOW}', '{BELOW}', '{GROK_FOREIGN}', 1, 'prepared'), \
                 ('{RECEIPT_ACKNOWLEDGED}', '{BELOW}', '{BELOW}', '{CLAUDE}', 1, \
                  'acknowledged');"
        ))
        .expect("seed the hub rows");
    Some(Hub {
        pool,
        client,
        _run: run,
    })
}

impl Hub {
    /// Every receipt's state, by id.
    fn receipts(&mut self) -> Value {
        let rows = self
            .client
            .query(
                "SELECT receipt_id::text, state FROM hook_receipt_effects ORDER BY receipt_id",
                &[],
            )
            .expect("read the receipts");
        let mut out = serde_json::Map::new();
        for row in rows {
            out.insert(row.get(0), Value::String(row.get(1)));
        }
        Value::Object(out)
    }

    /// The stored variables of one session.
    fn variables(&mut self, session: &str) -> Value {
        let row = self
            .client
            .query_one(
                "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
                &[&session],
            )
            .expect("read the variables");
        serde_json::from_str(&row.get::<_, String>(0)).expect("variables JSON")
    }

    fn snapshot(&mut self) -> Value {
        json!({
            "receipts": self.receipts(),
            "grok": self.variables(GROK),
            "grok_foreign": self.variables(GROK_FOREIGN),
        })
    }
}

/// The handler's answer as `{status, body}`, for one caller machine.
fn send(
    runtime: &tokio::runtime::Runtime,
    hub: &Hub,
    caller: Option<&str>,
    body: Vec<u8>,
) -> Value {
    let (status, body) = runtime.block_on(replay(
        Some(hub.pool.as_ref()),
        uuid(HUB),
        caller.map(uuid),
        Body::from(body),
    ));
    json!({"status": status.as_u16(), "body": body})
}

fn decision(disposition: &str, detail: &str) -> Value {
    json!({"status": StatusCode::OK.as_u16(), "body": {"disposition": disposition, "detail": detail}})
}

fn refusal(status: StatusCode, detail: &str) -> Value {
    json!({"status": status.as_u16(), "body": {"detail": detail}})
}

/// A replay body for `envelope`, with the request flags.
fn request(
    envelope_id: &str,
    envelope: Value,
    age_seconds: f64,
    processed: bool,
    live: bool,
) -> Vec<u8> {
    json!({
        "v": 1,
        "envelope_id": envelope_id,
        "envelope": envelope,
        "age_seconds": age_seconds,
        "processed": processed,
        "live": live,
    })
    .to_string()
    .into_bytes()
}

/// A capable envelope from `source` naming `session` in its header.
fn envelope(
    source: &str,
    hook_type: &str,
    session: Option<&str>,
    enqueued_at: Option<&str>,
) -> Value {
    let mut envelope = json!({
        "source": source,
        "hook_type": hook_type,
        "response_capability": CAPABILITY,
        "input_data": {},
        "headers": {},
    });
    if let Some(session) = session {
        envelope["headers"]["X-Gobby-Session-Id"] = json!(session);
    }
    if let Some(enqueued_at) = enqueued_at {
        envelope["enqueued_at"] = json!(enqueued_at);
    }
    envelope
}

/// The node's spool limit (`nodes/hooks/drain.rs:32`).
const SPOOL_LIMIT: usize = 16 * 1024 * 1024;

/// A processed envelope whose spool text fills `SPOOL_LIMIT` with `9e15` numbers, and the
/// request the node sends for it: parsed, re-serialized and wrapped as `drain.rs:354-368` does.
fn spool_limit_request() -> (usize, Vec<u8>) {
    let mut empty = envelope("claude", "stop", None, None);
    empty["input_data"]["synthetic_numbers"] = json!([]);
    let empty = empty.to_string();
    let (head, tail) = empty.split_once("[]").expect("the empty number list");
    // Each number adds `9e15` and, after the first, a comma.
    let count = (SPOOL_LIMIT - empty.len() + 1) / 5;
    let spooled = format!("{head}[{}]{tail}", vec!["9e15"; count].join(","));
    let envelope: Value = serde_json::from_str(&spooled).expect("the spooled envelope");
    let sent = request("n-spool-limit", envelope, 1.0, true, false);
    (spooled.len(), sent)
}

/// Collects every mismatch, so one run reports them all.
#[derive(Default)]
struct Rows(Vec<String>);

impl Rows {
    fn check(&mut self, name: &str, expected: Value, actual: Value) {
        if expected != actual {
            self.0.push(format!(
                "{name}:\n  expected {expected}\n  actual   {actual}"
            ));
        }
    }

    fn finish(self) {
        assert!(
            self.0.is_empty(),
            "{} row(s) differ:\n{}",
            self.0.len(),
            self.0.join("\n")
        );
    }
}

/// `node_hooks.py:41-62` and the request model at `:23-30`: identity first, even before an
/// unreadable body, then the strict body; nothing is read or written.
#[test]
fn replay_refuses_identity_and_bodies_before_any_read() {
    let Some(mut hub) = hub() else {
        return;
    };
    let runtime = runtime();
    let mut rows = Rows::default();
    let before = hub.snapshot();
    let good = json!({
        "v": 1,
        "envelope_id": "n-1767225600000-strict",
        "envelope": {"source": "claude", "hook_type": "notification"},
        "age_seconds": 1.0,
        "processed": true,
        "live": false,
    });
    let with = |key: &str, value: Value| {
        let mut body = good.clone();
        body[key] = value;
        body.to_string().into_bytes()
    };
    let without = |key: &str| {
        let mut body = good.clone();
        body.as_object_mut().expect("an object").remove(key);
        body.to_string().into_bytes()
    };
    rows.check(
        "no node identity",
        refusal(StatusCode::FORBIDDEN, "node_identity_required"),
        send(&runtime, &hub, None, good.to_string().into_bytes()),
    );
    rows.check(
        "no node identity and an unreadable body",
        refusal(StatusCode::FORBIDDEN, "node_identity_required"),
        send(&runtime, &hub, None, b"{\"v\":1,".to_vec()),
    );
    rows.check(
        "the hub's own machine",
        refusal(StatusCode::FORBIDDEN, "machine_is_local"),
        send(&runtime, &hub, Some(HUB), good.to_string().into_bytes()),
    );
    for (name, body, detail) in [
        ("not JSON", b"{\"v\":1,".to_vec(), "invalid_body"),
        ("a JSON array", b"[1]".to_vec(), "invalid_body"),
        ("version 2", with("v", json!(2)), "unsupported_version"),
        ("version as a string", with("v", json!("1")), "invalid_body"),
        (
            "version as a boolean",
            with("v", json!(true)),
            "invalid_body",
        ),
        ("version as a float", with("v", json!(1.0)), "invalid_body"),
        ("no version", without("v"), "invalid_body"),
        (
            "an extra field",
            with("synthetic_extra", json!(1)),
            "invalid_body",
        ),
        (
            "negative age",
            with("age_seconds", json!(-1.0)),
            "invalid_body",
        ),
        (
            "age as a string",
            with("age_seconds", json!("1")),
            "invalid_body",
        ),
        ("no envelope id", without("envelope_id"), "invalid_body"),
        (
            "envelope not an object",
            with("envelope", json!("synthetic")),
            "invalid_body",
        ),
        (
            "processed as a string",
            with("processed", json!("true")),
            "invalid_body",
        ),
        ("no live flag", without("live"), "invalid_body"),
    ] {
        rows.check(
            name,
            refusal(StatusCode::UNPROCESSABLE_ENTITY, detail),
            send(&runtime, &hub, Some(NODE), body),
        );
    }
    rows.check("nothing changed", before, hub.snapshot());
    rows.finish();
}

/// `replay_decision.py:133-190` in drain order, for the node's own machine.
#[test]
fn replay_decides_in_drain_order() {
    let Some(mut hub) = hub() else {
        return;
    };
    let runtime = runtime();
    let mut rows = Rows::default();
    let node = Some(NODE);
    let after_turn = "2026-01-03T00:00:00+00:00";
    let before_turn = "2026-01-01T00:00:00+00:00";

    // :143-149: Codex model-request hooks are transcript-owned.
    rows.check(
        "a Codex model request",
        decision("unlink", "transcript_owned"),
        send(
            &runtime,
            &hub,
            node,
            request(
                "n-codex",
                envelope("codex", "PreModelRequest", None, None),
                0.5,
                false,
                false,
            ),
        ),
    );
    // :150-158 with grok_pending_context.py:765-770,789-805: the header session's carrier
    // decides; under the retention window it is retained.
    rows.check(
        "a fresh Grok carrier",
        decision("retain", "grok_pending_delivery"),
        send(
            &runtime,
            &hub,
            node,
            request(
                CARRIER,
                envelope("grok", "stop", Some(GROK), None),
                1.0,
                true,
                false,
            ),
        ),
    );
    // :156-157: a lookup that fails retains. Natively the retain also covers a failure that
    // Python raises only for storage: the undecodable carrier holds the envelope, and the
    // processed flag below does not unlink it.
    rows.check(
        "an undecodable Grok carrier",
        decision("retain", "pending_delivery_lookup_failed"),
        send(
            &runtime,
            &hub,
            node,
            request(
                CARRIER,
                envelope("grok", "stop", Some(GROK_UNREADABLE), None),
                1.0,
                true,
                false,
            ),
        ),
    );
    rows.check(
        "the undecodable carrier is kept",
        json!("synthetic-unreadable"),
        hub.variables(GROK_UNREADABLE)["grok_pending_delivery"].clone(),
    );
    // grok_pending_context.py:767-770: another machine's session names no session here, so
    // its carrier is not consulted or moved; the fence admits it too (replay_fence.py:78-79).
    rows.check(
        "another machine's Grok carrier",
        decision("execute", ""),
        send(
            &runtime,
            &hub,
            node,
            request(
                CARRIER,
                envelope("grok", "stop", Some(GROK_FOREIGN), None),
                1.0,
                false,
                false,
            ),
        ),
    );
    rows.check(
        "another machine's carrier is untouched",
        json!(CARRIER),
        hub.variables(GROK_FOREIGN)["grok_pending_delivery"]["envelope_id"].clone(),
    );
    // :159-162: processed unlinks, then a live capable envelope is retained.
    rows.check(
        "a processed envelope",
        decision("unlink", ""),
        send(
            &runtime,
            &hub,
            node,
            request(
                "n-processed",
                envelope("claude", "stop", None, None),
                1.0,
                true,
                false,
            ),
        ),
    );
    // nodes/hooks/drain.rs:31-32,155-172,354-368: the node admits a spool file up to 16 MiB,
    // re-serializes it and wraps it. Exponent-form numbers grow the most on that round trip.
    let (spooled, sent) = spool_limit_request();
    rows.check(
        "the spooled envelope fills the node's limit",
        json!(true),
        json!(spooled <= SPOOL_LIMIT && spooled + 5 > SPOOL_LIMIT),
    );
    rows.check(
        "the request it sends is over three times that limit",
        json!(true),
        json!(sent.len() > 3 * SPOOL_LIMIT),
    );
    rows.check(
        "an envelope at the node's spool limit",
        decision("unlink", ""),
        send(&runtime, &hub, node, sent),
    );
    rows.check(
        "a live envelope",
        decision("retain", "live"),
        send(
            &runtime,
            &hub,
            node,
            request(
                "n-live",
                envelope("claude", "stop", None, None),
                1.0,
                false,
                true,
            ),
        ),
    );
    // replay_fence.py:83-97: a terminal session, an envelope older than the latest turn,
    // and a known session without an event time are archived.
    rows.check(
        "a terminal session",
        decision(
            "archived",
            "session is terminal; delayed replay cannot revive it",
        ),
        send(
            &runtime,
            &hub,
            node,
            request(
                "n-expired",
                envelope("claude", "stop", Some(EXPIRED), Some(after_turn)),
                1.0,
                false,
                false,
            ),
        ),
    );
    rows.check(
        "an envelope older than the latest turn",
        decision("archived", "envelope predates the latest turn-start event"),
        send(
            &runtime,
            &hub,
            node,
            request(
                "n-stale",
                envelope("claude", "stop", Some(CLAUDE), Some(before_turn)),
                1.0,
                false,
                false,
            ),
        ),
    );
    rows.check(
        "a known session without an event time",
        decision(
            "archived",
            "known session but no valid envelope event time to establish freshness",
        ),
        send(
            &runtime,
            &hub,
            node,
            request(
                "n-untimed",
                envelope("claude", "stop", Some(CLAUDE), None),
                1.0,
                false,
                false,
            ),
        ),
    );
    // :185-189: an expired tool decision is unlinked; anything else executes.
    rows.check(
        "a fresh tool decision",
        decision("unlink", "expired_tool_decision"),
        send(
            &runtime,
            &hub,
            node,
            request(
                "n-tool",
                envelope("claude", "pre-tool-use", Some(CLAUDE), Some(after_turn)),
                1.0,
                false,
                false,
            ),
        ),
    );
    rows.check(
        "a fresh envelope",
        decision("execute", ""),
        send(
            &runtime,
            &hub,
            node,
            request(
                "n-fresh",
                envelope("claude", "stop", Some(CLAUDE), Some(after_turn)),
                1.0,
                false,
                false,
            ),
        ),
    );
    // :178-183 with hook_receipts.py:310-330: below the capability floor the node's open
    // receipts for the envelope become terminal-undelivered; another machine's and settled
    // receipts stay.
    let mut below = envelope("claude", "stop", None, None);
    below["response_capability"] = json!("synthetic-old");
    rows.check(
        "an envelope below the capability floor",
        decision("below_floor", BELOW_FLOOR_DETAIL),
        send(
            &runtime,
            &hub,
            node,
            request(BELOW, below, 1.0, false, false),
        ),
    );
    rows.check(
        "receipts after the below-floor decision",
        json!({
            RECEIPT_NODE: "terminal-undelivered",
            RECEIPT_FOREIGN: "prepared",
            RECEIPT_ACKNOWLEDGED: "acknowledged",
        }),
        hub.receipts(),
    );
    // grok_pending_context.py:798-805: past the retention window the carrier is requeued.
    rows.check(
        "an expired Grok carrier",
        decision("requeued", "grok_pending_delivery"),
        send(
            &runtime,
            &hub,
            node,
            request(
                CARRIER,
                envelope("grok", "stop", Some(GROK), None),
                3_601.0,
                false,
                false,
            ),
        ),
    );
    rows.check(
        "the requeued carrier leaves the delivery",
        Value::Null,
        hub.variables(GROK)["grok_pending_delivery"].clone(),
    );
    rows.finish();
}

/// Sends a stop that names its session only by `external_id`, as `NODE`.
fn stop_by_provider_id(hub: &Hub, external_id: &str) -> Value {
    let mut stop = envelope("claude", "stop", None, Some("2026-01-03T00:00:00+00:00"));
    stop["input_data"]["session_id"] = json!(external_id);
    send(
        &runtime(),
        hub,
        Some(NODE),
        request("n-provider-id", stop, 1.0, false, false),
    )
}

/// RED: a newer row of another machine, in another project, hides the node's expired session,
/// so the fence lets the replay run.
#[test]
fn replay_fence_finds_the_nodes_session_behind_a_newer_foreign_row() {
    let mut hub = hub().expect("DATABASE_URL names the isolated test hub");
    hub.client
        .batch_execute(&format!(
            "INSERT INTO projects (id, name) VALUES ('{COLLIDING_PROJECT}', 'colliding-synthetic'); \
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                                   updated_at) VALUES \
                 ('{COLLIDING}', 'ext-expired', '{FOREIGN}', 'claude', '{COLLIDING_PROJECT}', \
                  'active', now() + interval '1 minute');"
        ))
        .expect("seed the colliding row");
    assert_eq!(
        stop_by_provider_id(&hub, "ext-expired"),
        decision(
            "archived",
            "session is terminal; delayed replay cannot revive it"
        )
    );
}

/// Control: another machine's expired session does not fence the node's replay.
#[test]
fn replay_fence_ignores_an_expired_session_of_another_machine() {
    let mut hub = hub().expect("DATABASE_URL names the isolated test hub");
    hub.client
        .batch_execute(&format!(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) \
             VALUES ('{COLLIDING}', 'ext-foreign-expired', '{FOREIGN}', 'claude', '{PROJECT}', \
                     'expired');"
        ))
        .expect("seed the foreign row");
    assert_eq!(
        stop_by_provider_id(&hub, "ext-foreign-expired"),
        decision("execute", "")
    );
}
