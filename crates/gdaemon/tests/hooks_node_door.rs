//! The hub's node hook routes, `POST /api/nodes/hooks/replay` and `POST /api/nodes/receipts`
//! (Python `src/gobby/servers/routes/node_hooks.py:41-47,50-61,64-108,111-136`), served by the
//! hooks family's claim rows while that family runs Native (HOOK-3 C5c).
//!
//! The node's identity is only the machine of the API key the front door verified
//! (`Caller::ApiKey`). Every other caller, a key with no usable machine included, is refused
//! 403 `node_identity_required` and the hub's own key 403 `machine_is_local`, both before any
//! row is read. A request with no credential is refused 401 by admission before the handler,
//! and an agent token 401 `route_not_permitted` (Python's capability matrix). A forged
//! `x-gobby-machine-id` header or envelope machine never changes whose rows are read, and
//! another machine's receipt answers exactly as a receipt with no row does.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use axum::body::Body;
use axum::http::{HeaderValue, Request};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::api_key_format;
use gobby_core::family::FamilyContext;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::FrontDoor;
use gobby_ingress::family::HooksFamily;
use gobby_test_support::credentials::mint_session_token;
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{GuardMode, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

use crate::fixture_database::migrated_database;
use crate::hooks_ingress::{
    DoorParts, HUB_MACHINE_ID, Home, PEER, PROJECT_ID, RemoteKey, SIGNING_KEY, composed_door,
    context, door_with, known_key, observe,
};

#[path = "hooks_node_door/archived_call.rs"]
mod archived_call;

const REPLAY: &str = "/api/nodes/hooks/replay";
const RECEIPTS: &str = "/api/nodes/receipts";
const HOST: &str = "127.0.0.1:60887";
const MACHINE_HEADER: &str = "x-gobby-machine-id";
const OWNER: &str = "00000000-0000-4000-8000-00000000c501";
const HUB: &str = HUB_MACHINE_ID;
/// The node whose key the requests present.
const NODE_A: &str = "00000000-0000-4000-8000-00000000c512";
/// Another node, whose rows node A must never reach.
const NODE_B: &str = "00000000-0000-4000-8000-00000000c513";
const PROJECT: &str = "00000000-0000-4000-8000-00000000c521";
const SESSION_A: &str = "00000000-0000-4000-8000-00000000c531";
const SESSION_B: &str = "00000000-0000-4000-8000-00000000c532";
/// Node A's prepared receipt the forged-header row acknowledges.
const RECEIPT_A_ACK: &str = "00000000-0000-4000-8000-00000000c541";
/// Node A's prepared receipt the control row releases.
const RECEIPT_A_RELEASE: &str = "00000000-0000-4000-8000-00000000c542";
/// Node B's prepared receipt.
const RECEIPT_B: &str = "00000000-0000-4000-8000-00000000c543";
/// A receipt id with no row.
const RECEIPT_ABSENT: &str = "00000000-0000-4000-8000-00000000c544";
const ENVELOPE_A: &str = "n-1767225600000-node-door-a";
const ENVELOPE_B: &str = "n-1767225600000-node-door-b";

/// A migrated run database holding the three machines, one session and receipts per node,
/// and the pool the door serves from. Fields drop in order, so the pool closes first.
struct Fixture {
    pool: Arc<Pool>,
    client: postgres::Client,
    _database: RunDatabase,
}

impl Fixture {
    fn new() -> Result<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
        ensure!(
            guard.mode == GuardMode::TestHub,
            "use the isolated test hub"
        );
        let database = migrated_database(&guard)?;
        let mut client = connect_readwrite_without_grant(database.url())?;
        client.batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{OWNER}', 'node-door@example.test', 'Synthetic', 'synthetic'); \
             INSERT INTO machines (id, hostname, owner_user_id) VALUES \
                 ('{HUB}', 'synthetic-hub', '{OWNER}'), \
                 ('{NODE_A}', 'synthetic-node-a', '{OWNER}'), \
                 ('{NODE_B}', 'synthetic-node-b', '{OWNER}'); \
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'node-door-synthetic'); \
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                                   seq_num) VALUES \
                 ('{SESSION_A}', 'ext-node-door-a', '{NODE_A}', 'claude', '{PROJECT}', \
                  'active', 1), \
                 ('{SESSION_B}', 'ext-node-door-b', '{NODE_B}', 'claude', '{PROJECT}', \
                  'active', 2); \
             INSERT INTO session_variables (session_id, variables) VALUES \
                 ('{SESSION_A}', '{{}}'::jsonb), ('{SESSION_B}', '{{}}'::jsonb);"
        ))?;
        for (receipt, envelope, session) in [
            (RECEIPT_A_ACK, ENVELOPE_A, SESSION_A),
            (RECEIPT_A_RELEASE, ENVELOPE_A, SESSION_A),
            (RECEIPT_B, ENVELOPE_B, SESSION_B),
        ] {
            client.execute(
                "INSERT INTO hook_receipt_effects (receipt_id, original_envelope_id, \
                     current_envelope_id, session_id, delivery_generation, state, \
                     staged_payload, transition_at) \
                 VALUES ($1::text::uuid, $2, $2, $3::text::uuid, 1, 'prepared', '{}'::jsonb, \
                         now())",
                &[&receipt, &envelope, &session],
            )?;
        }
        let pool = Arc::new(Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-node-door-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        Ok(Self {
            pool,
            client,
            _database: database,
        })
    }

    /// The whole stored row of `receipt`, byte for byte.
    fn row(&mut self, receipt: &str) -> Result<String> {
        Ok(self
            .client
            .query_one(
                "SELECT row_to_json(r)::text FROM hook_receipt_effects r \
                 WHERE receipt_id = $1::text::uuid",
                &[&receipt],
            )?
            .get(0))
    }

    /// The hooks-Native door whose one known key belongs to `machine`.
    fn door(&self, home: &Home, machine: &str) -> FrontDoor {
        door_with(
            &home.path,
            keyed(machine),
            DoorParts {
                serve_pool: Some(Arc::clone(&self.pool)),
                ..DoorParts::default()
            },
        )
    }
}

fn keyed(machine: &str) -> Arc<RemoteKey> {
    Arc::new(RemoteKey {
        known_hash: api_key_format::hash(&known_key()),
        machine_id: machine.into(),
        calls: AtomicUsize::new(0),
    })
}

fn peer() -> SocketAddr {
    PEER.parse().expect("the peer address")
}

/// A JSON post to `path` with `headers`.
fn post(path: &str, body: &[u8], headers: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::post(path)
        .body(Body::from(body.to_vec()))
        .expect("a node request");
    let map = request.headers_mut();
    map.insert("host", HeaderValue::from_static(HOST));
    map.insert("content-type", HeaderValue::from_static("application/json"));
    for (name, value) in headers {
        map.insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    request
}

fn bearer() -> String {
    format!("Bearer {}", known_key())
}

fn receipt(op: &str, receipt_id: &str) -> Vec<u8> {
    json!({"v": 1, "op": op, "receipt_id": receipt_id, "delivery_generation": 1})
        .to_string()
        .into_bytes()
}

/// A Codex model-request envelope, which the hub always unlinks as transcript-owned, whose
/// `input_data` names `machine`.
fn replay(machine: &str) -> Vec<u8> {
    json!({
        "v": 1,
        "envelope_id": "n-1767225600000-node-door-replay",
        "envelope": {
            "source": "codex",
            "hook_type": "PreModelRequest",
            "response_capability": "hook-response.v1",
            "input_data": {"machine_id": machine},
        },
        "age_seconds": 1.0,
        "processed": false,
        "live": false,
    })
    .to_string()
    .into_bytes()
}

/// One receipt row from node A: its name, body, headers and expected answer.
type ForeignRow<'a> = (&'a str, Vec<u8>, &'a [(&'a str, &'a str)], Value);

fn answer(status: u16, body: Value) -> Value {
    json!({"status": status, "body": body})
}

fn detail(status: u16, detail: &str) -> Value {
    answer(status, json!({"detail": detail}))
}

/// An admission refusal's status and code; its message text is admission's own.
fn admission_code(observed: &Value) -> Value {
    json!({"status": observed["status"], "code": observed["body"]["code"]})
}

fn not_acknowledged() -> Value {
    answer(
        200,
        json!({"acknowledged": false, "carrying_envelope_ids": []}),
    )
}

/// A plain test: the fixture's blocking client must never run inside an async runtime, so
/// the door is driven through a runtime of its own, declared after the fixture and so dropped
/// before it.
#[test]
fn node_routes_answer_only_the_keyed_node() -> Result<()> {
    let mut fixture = Fixture::new()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let send = |door: &FrontDoor, request: Request<Body>| {
        runtime.block_on(async { observe(door.handle(request, peer(), false).await).await })
    };
    let home = Home::new(Some(HUB));
    let node_a = fixture.door(&home, NODE_A);
    let hub_key = fixture.door(&home, HUB);
    let key = bearer();
    let authorized = [("authorization", key.as_str())];
    let forged = [("authorization", key.as_str()), (MACHINE_HEADER, NODE_B)];
    let before_b = fixture.row(RECEIPT_B)?;
    let before_a = fixture.row(RECEIPT_A_ACK)?;
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    let mut check = |name: &str, want: Value, got: Value| {
        expected.push(json!({"row": name, "answer": want}));
        actual.push(json!({"row": name, "answer": got}));
    };

    for path in [REPLAY, RECEIPTS] {
        let body = if path == REPLAY {
            replay(NODE_A)
        } else {
            receipt("release", RECEIPT_B)
        };
        let unauthenticated = send(&node_a, post(path, &body, &[]));
        check(
            &format!("{path}: no credential"),
            json!({"status": 401, "code": "missing_auth"}),
            admission_code(&unauthenticated),
        );
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let token = mint_session_token(
            &*SIGNING_KEY,
            SESSION_A,
            PROJECT_ID,
            HUB,
            i64::try_from(now)?,
            3600,
        );
        let agent = format!("Bearer {token}");
        let agent_headers = [
            ("authorization", agent.as_str()),
            ("x-gobby-session-id", SESSION_A),
            ("x-gobby-project-id", PROJECT_ID),
        ];
        let refused = send(&node_a, post(path, &body, &agent_headers));
        check(
            &format!("{path}: agent token"),
            json!({"status": 401, "code": "route_not_permitted"}),
            admission_code(&refused),
        );
        check(
            &format!("{path}: the hub's own key"),
            detail(403, "machine_is_local"),
            send(&hub_key, post(path, &body, &authorized)),
        );
        check(
            &format!("{path}: an unreadable body"),
            detail(422, "invalid_body"),
            send(&node_a, post(path, b"not json", &authorized)),
        );
    }

    let unlinked = answer(
        200,
        json!({"disposition": "unlink", "detail": "transcript_owned"}),
    );
    for (name, machine) in [
        ("replay from node A", NODE_A),
        ("replay whose envelope names node B", NODE_B),
    ] {
        check(
            name,
            unlinked.clone(),
            send(&node_a, post(REPLAY, &replay(machine), &authorized)),
        );
    }

    let foreign_rows: [ForeignRow; 6] = [
        (
            "acknowledging node B's receipt",
            receipt("ack", RECEIPT_B),
            &authorized,
            not_acknowledged(),
        ),
        (
            "acknowledging a receipt with no row",
            receipt("ack", RECEIPT_ABSENT),
            &authorized,
            not_acknowledged(),
        ),
        (
            "releasing node B's receipt",
            receipt("release", RECEIPT_B),
            &authorized,
            answer(200, json!({"released": false})),
        ),
        (
            "releasing a receipt with no row",
            receipt("release", RECEIPT_ABSENT),
            &authorized,
            answer(200, json!({"released": false})),
        ),
        (
            "acknowledging node B's receipt under a header naming node B",
            receipt("ack", RECEIPT_B),
            &forged,
            not_acknowledged(),
        ),
        (
            "acknowledging node B's receipt with a body naming node B",
            json!({
                "v": 1, "op": "ack", "receipt_id": RECEIPT_B, "delivery_generation": 1,
                "machine_id": NODE_B, "session_id": SESSION_B,
            })
            .to_string()
            .into_bytes(),
            &authorized,
            detail(422, "invalid_body"),
        ),
    ];
    for (name, body, headers, want) in foreign_rows {
        let got = send(&node_a, post(RECEIPTS, &body, headers));
        check(name, want, got);
    }
    check(
        "node B's receipt row is byte-unchanged",
        json!(before_b),
        json!(fixture.row(RECEIPT_B)?),
    );
    check(
        "node A's receipt row is unchanged by the refusals",
        json!(before_a),
        json!(fixture.row(RECEIPT_A_ACK)?),
    );

    check(
        "a header naming node B acknowledges node A's own receipt as node A",
        answer(
            200,
            json!({"acknowledged": true, "carrying_envelope_ids": [ENVELOPE_A]}),
        ),
        send(
            &node_a,
            post(RECEIPTS, &receipt("ack", RECEIPT_A_ACK), &forged),
        ),
    );
    check(
        "releasing node A's own receipt",
        answer(200, json!({"released": true})),
        send(
            &node_a,
            post(
                RECEIPTS,
                &receipt("release", RECEIPT_A_RELEASE),
                &authorized,
            ),
        ),
    );
    check(
        "node B's receipt row is still byte-unchanged",
        json!(before_b),
        json!(fixture.row(RECEIPT_B)?),
    );
    assert_eq!(actual, expected);
    Ok(())
}

/// Every admission but a node's key, at the family's claim seam with no serve pool: each is
/// refused 403 before anything could read a row, never 500 for the missing pool.
#[tokio::test]
async fn node_routes_refuse_other_callers_before_any_read() {
    let home = Home::new(Some(HUB));
    let state = Arc::new(context(&home.path, DoorParts::default()));
    let family = HooksFamily::<Arc<FamilyContext>>::new(|state| state.as_ref());
    let api_key = |machine: &str| Caller::ApiKey {
        user_id: "synthetic-user".into(),
        machine_id: machine.into(),
        key_id: "synthetic-key".into(),
    };
    let agent = Caller::Agent(AgentClaims {
        kind: "session".into(),
        session_id: SESSION_A.into(),
        project_id: PROJECT_ID.into(),
        machine_id: NODE_A.into(),
        agent_run_id: None,
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    });
    let callers = [
        (
            "no identity",
            Admission::Unauthenticated,
            "node_identity_required",
        ),
        (
            "break-glass",
            Admission::Admitted(Caller::BreakGlass),
            "node_identity_required",
        ),
        (
            "a browser session",
            Admission::Admitted(Caller::Browser {
                user_id: "synthetic-user".into(),
            }),
            "node_identity_required",
        ),
        (
            "an agent token",
            Admission::Admitted(agent),
            "node_identity_required",
        ),
        (
            "a key with no machine",
            Admission::Admitted(api_key("")),
            "node_identity_required",
        ),
        (
            "a key whose machine is no UUID",
            Admission::Admitted(api_key("synthetic-remote-machine")),
            "node_identity_required",
        ),
        (
            "the hub's own key",
            Admission::Admitted(api_key(HUB)),
            "machine_is_local",
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for path in [REPLAY, RECEIPTS] {
        let body = if path == REPLAY {
            replay(NODE_A)
        } else {
            receipt("release", RECEIPT_B)
        };
        for (name, admission, code) in &callers {
            let mut request = post(path, &body, &[]);
            request.extensions_mut().insert(admission.clone());
            let got = match family.serve_claim(&state, peer(), request).await {
                Err(response) => observe(response).await,
                Ok(_) => json!("passed on unanswered"),
            };
            expected.push(json!({"row": format!("{path}: {name}"), "answer": detail(403, code)}));
            actual.push(json!({"row": format!("{path}: {name}"), "answer": got}));
        }
    }
    assert_eq!(actual, expected);
}
