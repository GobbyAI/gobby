//! The hub's node receipt decision, called directly while its route stays unregistered.
//!
//! Python serves `POST /api/nodes/receipts` today
//! (`src/gobby/servers/routes/node_hooks.py:33-62,65-108,130-134`). The release compare-and-set
//! comes from `src/gobby/storage/hook_receipts.py:198-215`. The node's identity is the machine
//! of the API key the front door resolved, so the handler takes it as an argument; the hub's own
//! machine is an argument too. Identity is refused before the body is read, and the body is
//! validated before any read. A receipt whose session belongs to another machine, or that does
//! not exist, gets the refusal shape for its operation and nothing changes.
//!
//! An acknowledgment commits the receipt and its staged effects in one transaction, with the
//! settlement rules of the local delivery path (`hook_receipt_settlement.rs`): effects that
//! target another session, or a carried message without a row, leave the receipt prepared.
//! A receipt retired to terminal-undelivered is still acknowledged within Python's 24-hour
//! window (`hook_receipts.py:16,149-170`). The rows seed Python-shaped rows (D19) and skip
//! when no test database URL is set.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_ingress::node_hooks::receipts;
use gobby_test_support::database::RunDatabase;
use serde_json::{Value, json};
use uuid::Uuid;

const USER: &str = "00000000-0000-4000-8000-00000000f001";
const HUB: &str = "00000000-0000-4000-8000-00000000f101";
const NODE: &str = "00000000-0000-4000-8000-00000000f102";
const FOREIGN: &str = "00000000-0000-4000-8000-00000000f103";
const PROJECT: &str = "00000000-0000-4000-8000-00000000f201";
/// A session on the calling node.
const SESSION: &str = "00000000-0000-4000-8000-00000000f301";
/// A session on another node.
const SESSION_FOREIGN: &str = "00000000-0000-4000-8000-00000000f302";
const ENVELOPE: &str = "n-1767225600000-receipt";
/// The node's prepared receipt, at delivery generation 2.
const RECEIPT: &str = "00000000-0000-4000-8000-00000000f401";
/// Another node's prepared receipt.
const RECEIPT_FOREIGN: &str = "00000000-0000-4000-8000-00000000f402";
/// A receipt id with no row.
const RECEIPT_ABSENT: &str = "00000000-0000-4000-8000-00000000f403";
/// Another session on the calling node.
const SESSION_OTHER: &str = "00000000-0000-4000-8000-00000000f303";
/// An undelivered message to `SESSION`, carried by `RECEIPT_ACK`.
const MESSAGE: &str = "00000000-0000-4000-8000-00000000f501";
/// A message id with no row.
const MESSAGE_ABSENT: &str = "00000000-0000-4000-8000-00000000f502";
const ORIGINAL: &str = "n-1767225600000-original";
const CURRENT: &str = "n-1767225600000-current";
const WINDOW_ENVELOPE: &str = "n-1767225600000-window";
/// The node's prepared receipt at generation 1, whose staged effects write `SESSION`.
const RECEIPT_ACK: &str = "00000000-0000-4000-8000-00000000f404";
/// A prepared receipt of `SESSION` whose staged effects target `SESSION_OTHER`.
const RECEIPT_CROSS: &str = "00000000-0000-4000-8000-00000000f405";
/// A prepared receipt of `SESSION` carrying a message id with no row.
const RECEIPT_MESSAGE_ABSENT: &str = "00000000-0000-4000-8000-00000000f406";
/// A receipt retired to terminal-undelivered an hour ago, inside the acknowledgment window.
const RECEIPT_WINDOW: &str = "00000000-0000-4000-8000-00000000f407";
/// A receipt retired to terminal-undelivered 25 hours ago, past the acknowledgment window.
const RECEIPT_EXPIRED: &str = "00000000-0000-4000-8000-00000000f408";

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
                application_name: "gobby-gdaemon-hooks-receipts-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a pool"),
    );
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{USER}', 'hooks-receipts@example.test', 'Synthetic', 'synthetic'); \
             INSERT INTO machines (id, hostname, owner_user_id) VALUES \
                 ('{HUB}', 'synthetic-hub', '{USER}'), \
                 ('{NODE}', 'synthetic-node', '{USER}'), \
                 ('{FOREIGN}', 'synthetic-foreign', '{USER}'); \
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'hooks-receipts-synthetic'); \
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                                   seq_num) VALUES \
                 ('{SESSION}', 'ext-receipt', '{NODE}', 'claude', '{PROJECT}', 'active', 1), \
                 ('{SESSION_FOREIGN}', 'ext-receipt-foreign', '{FOREIGN}', 'claude', \
                  '{PROJECT}', 'active', 2), \
                 ('{SESSION_OTHER}', 'ext-receipt-other', '{NODE}', 'claude', '{PROJECT}', \
                  'active', 3); \
             INSERT INTO session_variables (session_id, variables) VALUES \
                 ('{SESSION}', jsonb_build_object('synthetic_set', jsonb_build_array('a'))), \
                 ('{SESSION_OTHER}', '{{}}'::jsonb); \
             INSERT INTO inter_session_messages (id, from_session, to_session, content, \
                 priority, sent_at, message_type, delivered_at) VALUES \
                 ('{MESSAGE}', '{SESSION_OTHER}', '{SESSION}', 'synthetic message', 'normal', \
                  now(), 'message', NULL); \
             INSERT INTO hook_receipt_effects (receipt_id, original_envelope_id, \
                 current_envelope_id, session_id, delivery_generation, state) VALUES \
                 ('{RECEIPT}', '{ENVELOPE}', '{ENVELOPE}', '{SESSION}', 2, 'prepared'), \
                 ('{RECEIPT_FOREIGN}', '{ENVELOPE}', '{ENVELOPE}', '{SESSION_FOREIGN}', 1, \
                  'prepared');"
        ))
        .expect("seed the hub rows");
    let staged = [
        (
            RECEIPT_ACK,
            ORIGINAL,
            CURRENT,
            "prepared",
            0,
            json!({
                "session_variables": {"synthetic_flag": "set"},
                "append_set_variables": {"synthetic_set": ["b"]},
                "pending_message_ids": [MESSAGE],
                "pending_message_session_id": SESSION,
            }),
        ),
        (
            RECEIPT_CROSS,
            ENVELOPE,
            ENVELOPE,
            "prepared",
            0,
            json!({"session_id": SESSION_OTHER, "session_variables": {"synthetic_flag": "cross"}}),
        ),
        (
            RECEIPT_MESSAGE_ABSENT,
            ENVELOPE,
            ENVELOPE,
            "prepared",
            0,
            json!({"pending_message_ids": [MESSAGE_ABSENT], "pending_message_session_id": SESSION}),
        ),
        (
            RECEIPT_WINDOW,
            WINDOW_ENVELOPE,
            WINDOW_ENVELOPE,
            "terminal-undelivered",
            1,
            json!({}),
        ),
        (
            RECEIPT_EXPIRED,
            ENVELOPE,
            ENVELOPE,
            "terminal-undelivered",
            25,
            json!({}),
        ),
    ];
    for (receipt, original, current, state, hours_ago, payload) in staged {
        client
            .execute(
                "INSERT INTO hook_receipt_effects (receipt_id, original_envelope_id, \
                     current_envelope_id, session_id, delivery_generation, state, \
                     staged_payload, transition_at) \
                 VALUES ($1::text::uuid, $2, $3, $4::text::uuid, 1, $5, $6::text::jsonb, \
                         now() - make_interval(hours => $7))",
                &[
                    &receipt,
                    &original,
                    &current,
                    &SESSION,
                    &state,
                    &payload.to_string(),
                    &hours_ago,
                ],
            )
            .expect("seed a staged receipt");
    }
    Some(Hub {
        pool,
        client,
        _run: run,
    })
}

impl Hub {
    /// Every receipt's state and generation, by id.
    fn receipts(&mut self) -> Value {
        let rows = self
            .client
            .query(
                "SELECT receipt_id::text, state, delivery_generation \
                 FROM hook_receipt_effects ORDER BY receipt_id",
                &[],
            )
            .expect("read the receipts");
        let mut out = serde_json::Map::new();
        for row in rows {
            out.insert(
                row.get(0),
                json!({"state": row.get::<_, String>(1), "generation": row.get::<_, i32>(2)}),
            );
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

    /// Whether `MESSAGE` is marked delivered.
    fn delivered(&mut self) -> bool {
        self.client
            .query_one(
                "SELECT delivered_at IS NOT NULL FROM inter_session_messages \
                 WHERE id = $1::text::uuid",
                &[&MESSAGE],
            )
            .expect("read the message")
            .get(0)
    }

    /// Every row an acknowledgment may change.
    fn snapshot(&mut self) -> Value {
        json!({
            "receipts": self.receipts(),
            "session": self.variables(SESSION),
            "other": self.variables(SESSION_OTHER),
            "delivered": self.delivered(),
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
    let (status, body) = runtime.block_on(receipts(
        Some(hub.pool.as_ref()),
        uuid(HUB),
        caller.map(uuid),
        Body::from(body),
    ));
    json!({"status": status.as_u16(), "body": body})
}

/// A receipt body for one operation.
fn request(op: &str, receipt_id: &str, generation: i64) -> Vec<u8> {
    json!({"v": 1, "op": op, "receipt_id": receipt_id, "delivery_generation": generation})
        .to_string()
        .into_bytes()
}

fn answer(body: Value) -> Value {
    json!({"status": StatusCode::OK.as_u16(), "body": body})
}

fn refusal(status: StatusCode, detail: &str) -> Value {
    json!({"status": status.as_u16(), "body": {"detail": detail}})
}

fn not_acknowledged() -> Value {
    answer(json!({"acknowledged": false, "carrying_envelope_ids": []}))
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

    /// Empty when every row matched; otherwise the count and each mismatch.
    fn report(self) -> String {
        if self.0.is_empty() {
            return String::new();
        }
        format!("{} row(s) differ:\n{}", self.0.len(), self.0.join("\n"))
    }
}

/// `node_hooks.py:41-62` and the request model at `:33-38`: identity first, even before an
/// unreadable body, then the strict body; nothing is read or written.
#[test]
fn receipts_refuse_identity_and_bodies_before_any_read() {
    let Some(mut hub) = hub() else {
        return;
    };
    let runtime = runtime();
    let mut rows = Rows::default();
    let before = hub.receipts();
    let good = json!({"v": 1, "op": "release", "receipt_id": RECEIPT, "delivery_generation": 2});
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
    let invalid = refusal(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
    let cases: Vec<(&str, Option<&str>, Vec<u8>, Value)> = vec![
        (
            "no resolved key, even with an unreadable body",
            None,
            b"not json".to_vec(),
            refusal(StatusCode::FORBIDDEN, "node_identity_required"),
        ),
        (
            "the hub's own machine",
            Some(HUB),
            good.to_string().into_bytes(),
            refusal(StatusCode::FORBIDDEN, "machine_is_local"),
        ),
        (
            "a body that is not JSON",
            Some(NODE),
            b"not json".to_vec(),
            invalid.clone(),
        ),
        ("a JSON array", Some(NODE), b"[]".to_vec(), invalid.clone()),
        (
            "an integer version other than 1",
            Some(NODE),
            with("v", json!(2)),
            refusal(StatusCode::UNPROCESSABLE_ENTITY, "unsupported_version"),
        ),
        (
            "a boolean version",
            Some(NODE),
            with("v", json!(true)),
            invalid.clone(),
        ),
        (
            "a float version",
            Some(NODE),
            with("v", json!(1.0)),
            invalid.clone(),
        ),
        (
            "a missing version",
            Some(NODE),
            without("v"),
            invalid.clone(),
        ),
        (
            "another operation",
            Some(NODE),
            with("op", json!("settle")),
            invalid.clone(),
        ),
        (
            "a missing operation",
            Some(NODE),
            without("op"),
            invalid.clone(),
        ),
        (
            "an extra field",
            Some(NODE),
            with("extra", json!(1)),
            invalid.clone(),
        ),
        (
            "a receipt id that is not a UUID",
            Some(NODE),
            with("receipt_id", json!("receipt")),
            invalid.clone(),
        ),
        (
            "a numeric receipt id",
            Some(NODE),
            with("receipt_id", json!(7)),
            invalid.clone(),
        ),
        (
            "delivery generation 0",
            Some(NODE),
            with("delivery_generation", json!(0)),
            invalid.clone(),
        ),
        (
            "a boolean delivery generation",
            Some(NODE),
            with("delivery_generation", json!(true)),
            invalid.clone(),
        ),
        (
            "a float delivery generation",
            Some(NODE),
            with("delivery_generation", json!(2.0)),
            invalid.clone(),
        ),
        (
            "a string delivery generation",
            Some(NODE),
            with("delivery_generation", json!("2")),
            invalid.clone(),
        ),
        (
            "a missing delivery generation",
            Some(NODE),
            without("delivery_generation"),
            invalid,
        ),
    ];
    for (name, caller, body, expected) in cases {
        rows.check(name, expected, send(&runtime, &hub, caller, body));
    }
    rows.check("nothing changed", before, hub.receipts());
    let report = rows.report();
    assert!(report.is_empty(), "{report}");
}

/// `node_hooks.py:65-87` and `hook_receipts.py:198-215`: only the caller machine's receipt, at
/// its current generation and still prepared, is released. Another machine's receipt and an
/// absent one get the refusal shape of their operation, and nothing changes.
#[test]
fn receipts_release_only_the_callers_prepared_generation() {
    let Some(mut hub) = hub() else {
        return;
    };
    let runtime = runtime();
    let mut rows = Rows::default();
    let unchanged = hub.receipts();
    let released = answer(json!({"released": true}));
    let not_released = answer(json!({"released": false}));
    let cases: Vec<(&str, Vec<u8>, Value)> = vec![
        (
            "acknowledging another machine's receipt",
            request("ack", RECEIPT_FOREIGN, 1),
            not_acknowledged(),
        ),
        (
            "acknowledging an absent receipt",
            request("ack", RECEIPT_ABSENT, 1),
            not_acknowledged(),
        ),
        (
            "releasing another machine's receipt",
            request("release", RECEIPT_FOREIGN, 1),
            not_released.clone(),
        ),
        (
            "releasing an absent receipt",
            request("release", RECEIPT_ABSENT, 1),
            not_released.clone(),
        ),
        (
            "releasing an older generation",
            request("release", RECEIPT, 1),
            not_released.clone(),
        ),
    ];
    for (name, body, expected) in cases {
        rows.check(name, expected, send(&runtime, &hub, Some(NODE), body));
    }
    rows.check(
        "refusals changed nothing",
        unchanged.clone(),
        hub.receipts(),
    );

    rows.check(
        "releasing the node's prepared receipt",
        released,
        send(&runtime, &hub, Some(NODE), request("release", RECEIPT, 2)),
    );
    let mut after = unchanged;
    after[RECEIPT]["state"] = json!("released");
    rows.check(
        "only that receipt is released",
        after.clone(),
        hub.receipts(),
    );
    rows.check(
        "releasing it again",
        not_released,
        send(&runtime, &hub, Some(NODE), request("release", RECEIPT, 2)),
    );
    rows.check("a second release changes nothing", after, hub.receipts());
    let report = rows.report();
    assert!(report.is_empty(), "{report}");
}

/// `node_hooks.py:88-108` and `replay_decision.py:20-77`: the caller machine's receipt at its
/// generation, prepared or retired inside the window, is acknowledged once, and its staged
/// effects commit with it. Three refusals are deliberate native differences: a receipt whose
/// effects target another session is left prepared (Python writes that session), a receipt
/// whose carried message has no row is left prepared (Python marks what it finds), and both
/// change nothing.
#[test]
fn receipts_acknowledge_commits_effects_once() {
    let Some(mut hub) = hub() else {
        return;
    };
    let runtime = runtime();
    let mut rows = Rows::default();
    let unchanged = hub.snapshot();
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "acknowledging another generation",
            request("ack", RECEIPT_ACK, 2),
        ),
        (
            "acknowledging effects that target another session",
            request("ack", RECEIPT_CROSS, 1),
        ),
        (
            "acknowledging a message that has no row",
            request("ack", RECEIPT_MESSAGE_ABSENT, 1),
        ),
        (
            "acknowledging a receipt retired past the window",
            request("ack", RECEIPT_EXPIRED, 1),
        ),
    ];
    for (name, body) in cases {
        rows.check(
            name,
            not_acknowledged(),
            send(&runtime, &hub, Some(NODE), body),
        );
    }
    rows.check(
        "refusals changed nothing",
        unchanged.clone(),
        hub.snapshot(),
    );

    rows.check(
        "acknowledging the node's prepared receipt",
        answer(json!({"acknowledged": true, "carrying_envelope_ids": [ORIGINAL, CURRENT]})),
        send(&runtime, &hub, Some(NODE), request("ack", RECEIPT_ACK, 1)),
    );
    let mut after = unchanged;
    after["receipts"][RECEIPT_ACK]["state"] = json!("acknowledged");
    after["session"] = json!({"synthetic_set": ["a", "b"], "synthetic_flag": "set"});
    after["delivered"] = json!(true);
    rows.check(
        "the receipt and its effects commit together",
        after.clone(),
        hub.snapshot(),
    );
    rows.check(
        "acknowledging it again",
        not_acknowledged(),
        send(&runtime, &hub, Some(NODE), request("ack", RECEIPT_ACK, 1)),
    );
    rows.check(
        "a second acknowledgment changes nothing",
        after.clone(),
        hub.snapshot(),
    );

    rows.check(
        "acknowledging a receipt retired inside the window",
        answer(json!({"acknowledged": true, "carrying_envelope_ids": [WINDOW_ENVELOPE]})),
        send(
            &runtime,
            &hub,
            Some(NODE),
            request("ack", RECEIPT_WINDOW, 1),
        ),
    );
    after["receipts"][RECEIPT_WINDOW]["state"] = json!("acknowledged");
    rows.check("only that receipt changes", after, hub.snapshot());
    let report = rows.report();
    assert!(report.is_empty(), "{report}");
}

#[test]
fn dormant_receipt_ack_preserves_machine_generation_and_commit_outcomes() -> anyhow::Result<()> {
    use gobby_core::write_fence::WriteFence;
    use gobby_daemon::hook_receipt_ack::{HubReceiptAck, ReceiptAck, ReceiptAckOutcome};

    let Some(mut hub) = hub() else {
        return Ok(());
    };
    hub.client.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ('receipt-ack-fixture', 1, 'synthetic')",
        &[],
    )?;
    let build_pool = |epoch| -> anyhow::Result<Pool> {
        Ok(Pool::build(
            hub._run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-receipt-ack-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new("receipt-ack-fixture", epoch)))
    };
    let lost_fence = build_pool(2)?;
    let current_fence = build_pool(1)?;
    let runtime = runtime();
    let lost = HubReceiptAck::new(Arc::new(lost_fence));
    let ack = HubReceiptAck::new(Arc::new(current_fence));
    let node = uuid(NODE);
    let receipt = uuid(RECEIPT_ACK);
    let initial = hub.snapshot();

    assert_eq!(
        runtime.block_on(lost.acknowledge(node, receipt, 1, CURRENT)),
        ReceiptAckOutcome::Failed,
    );
    assert_eq!(hub.snapshot(), initial);
    assert_eq!(
        runtime.block_on(ack.acknowledge(uuid(HUB), receipt, 1, CURRENT)),
        ReceiptAckOutcome::Refused,
        "a completed machine mismatch must be a refusal",
    );
    assert_eq!(
        runtime.block_on(ack.acknowledge(node, uuid(RECEIPT_ABSENT), 1, CURRENT)),
        ReceiptAckOutcome::Absent,
    );
    assert_eq!(
        runtime.block_on(ack.acknowledge(node, uuid(RECEIPT), 1, ENVELOPE)),
        ReceiptAckOutcome::Stale,
    );
    assert_eq!(
        runtime.block_on(ack.acknowledge(node, receipt, 2, CURRENT)),
        ReceiptAckOutcome::Unknown,
    );
    assert_eq!(
        runtime.block_on(ack.acknowledge(node, receipt, 1, ENVELOPE)),
        ReceiptAckOutcome::Refused,
    );
    assert_eq!(
        runtime.block_on(ack.acknowledge(node, uuid(RECEIPT_CROSS), 1, ENVELOPE)),
        ReceiptAckOutcome::Refused,
    );
    assert_eq!(hub.snapshot(), initial);

    let committed = ReceiptAckOutcome::Committed {
        carrying_envelope_ids: vec![ORIGINAL.to_owned(), CURRENT.to_owned()],
    };
    assert_eq!(
        runtime.block_on(ack.acknowledge(node, receipt, 1, CURRENT)),
        committed
    );
    let mut after = initial;
    after["receipts"][RECEIPT_ACK]["state"] = json!("acknowledged");
    after["session"] = json!({"synthetic_set": ["a", "b"], "synthetic_flag": "set"});
    after["delivered"] = json!(true);
    assert_eq!(hub.snapshot(), after);
    assert_eq!(
        runtime.block_on(ack.acknowledge(node, receipt, 1, CURRENT)),
        committed
    );
    assert_eq!(hub.snapshot(), after);
    Ok(())
}
