#![cfg(unix)]

use super::{
    Body, FrontDoorState, JSON, Method, Request, RouteBackend, RouteFamily, RouteTable, StatusCode,
    TIMEOUT, WRITE_OK, compare_state, json, log_path, python, record, records, reply, report,
    waived,
};
use anyhow::{Context, Result};
use axum::Router;
use axum::routing::{get, post};
use chrono::{DateTime, Utc};
use gobby_agents::attention::{AttentionState, AttentionStore, AttentionTransition};
use gobby_agents::attention_family::AttentionFamily;
use gobby_agents::host::{
    AttentionAnswer, AttentionHost, NodeComposer, ResponseTargetError, ResponseTerminal,
    ResponseWrite, WakeEffect, WakeState, WakeTerminal,
};
use gobby_core::admission::Caller;
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, PathMatch};
use gobby_daemon::front_door::FrontDoor;
use gobby_daemon::front_door::browser_testing::ObservedPeer;
use gobby_daemon::front_door::compare::{CompareLog, Outcome};
use gobby_daemon::front_door::routes::FAMILIES;
use gobby_daemon::front_door::waivers::WaiverManifest;
use http_body_util::BodyExt;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tokio_postgres::NoTls;
use uuid::Uuid;

const ROSTER: &str = "/api/attention/roster";
const CREDENTIAL: &str = "bg-0123456789abcdefghijklmnopqrstuvwxyzABCD";
const WRITES: [(&str, &[u8]); 3] = [
    (
        "/api/attention/session:00000000-0000-4000-8000-000000000001/metadata",
        br#"{"text":"working","ttl_ms":1000}"#,
    ),
    (
        "/api/attention/session:00000000-0000-4000-8000-000000000001/seen",
        br#"{"attention_id":"episode-python"}"#,
    ),
    (
        "/api/attention/session:00000000-0000-4000-8000-000000000001/respond",
        br#"{"attention_id":"episode-python","fingerprint":"fixture","answer":{"text":"yes"}}"#,
    ),
];
static NATIVE_WRITES: AtomicUsize = AtomicUsize::new(0);
static ATTENTION_FAMILY: OnceLock<AttentionFamily> = OnceLock::new();

pub(super) const PROXIED_ROSTER: &str = r#"{
    "epoch":"6eb28670-7d2c-4231-9019-0e8a3bafe4f7","seq":11,"entries":[{
        "entry_id":"session:fixture","attention":{
            "attention_id":"episode-python","since":"2026-12-16T19:00:00Z",
            "seen_at":"2026-12-16T19:00:01Z","payload":{"since":"stable"}
        }
    }]
}"#;

const NATIVE_ROSTER: &str = r#"{
    "epoch":"b23a4505-83c3-43e5-990f-6d8ba7903941","seq":2,"entries":[{
        "entry_id":"session:fixture","attention":{
            "attention_id":"episode-rust","since":"2026-12-16T19:00:02Z",
            "seen_at":"2026-12-16T19:00:03Z","payload":{"since":"stable"}
        }
    }]
}"#;

struct RosterFixture;

impl RouteFamily<FrontDoorState> for RosterFixture {
    fn name(&self) -> &'static str {
        "attention"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/attention"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
            .route(
                ROSTER,
                get(|uri: axum::http::Uri| async move {
                    let body = match uri.query() {
                        Some("stable-mismatch") => NATIVE_ROSTER.replace("stable", "changed"),
                        Some("null-marker") => {
                            NATIVE_ROSTER.replace("\"2026-12-16T19:00:03Z\"", "null")
                        }
                        _ => NATIVE_ROSTER.to_owned(),
                    };
                    ([(axum::http::header::CONTENT_TYPE, JSON)], body)
                }),
            )
            .route(
                "/api/attention/{entry}/{action}",
                post(|| async {
                    NATIVE_WRITES.fetch_add(1, Ordering::SeqCst);
                    reply(StatusCode::IM_A_TEAPOT, JSON, "{}")
                }),
            )
    }
}

pub(super) fn attention_state(
    backend: std::net::SocketAddr,
    home: &Path,
    family: &'static dyn RouteFamily<FrontDoorState>,
    mode: RouteBackend,
) -> (FrontDoorState, RouteTable) {
    let mut credential = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(home.join("break_glass"))
        .expect("credential file");
    credential
        .write_all(CREDENTIAL.as_bytes())
        .expect("credential contents");
    let (state, _) = compare_state(backend, home);
    let state = state.with_credential_home(home.to_owned());
    let modes = BTreeMap::from([(family.name().to_owned(), mode)]);
    let table = RouteTable::new(&[family], &modes, &state);
    (state, table)
}

fn attention_request(method: Method, target: &str, body: &[u8]) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(target)
        .header("host", "localhost")
        .header("x-gobby-break-glass", CREDENTIAL)
        .body(Body::from(bytes::Bytes::copy_from_slice(body)))
        .expect("request")
}

pub(super) async fn send_attention(
    table: &RouteTable,
    state: &FrontDoorState,
    method: Method,
    target: &str,
    body: &[u8],
) -> (StatusCode, bytes::Bytes) {
    let mut request = attention_request(method, target, body);
    request
        .extensions_mut()
        .insert(ObservedPeer(([127, 0, 0, 1], 8080).into()));
    let response = tokio::time::timeout(TIMEOUT, table.dispatch(state, request))
        .await
        .expect("attention dispatch timed out");
    let status = response.status();
    let body = response.into_body().collect().await.expect("response body");
    (status, body.to_bytes())
}

#[tokio::test]
async fn roster_compare_normalizes_only_cursor_clock_and_episode_id() {
    let (backend, _) = python().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) =
        attention_state(backend, home.path(), &RosterFixture, RouteBackend::Compare);

    for target in [
        ROSTER,
        "/api/attention/roster?stable-mismatch",
        "/api/attention/roster?null-marker",
    ] {
        let (status, body) = send_attention(&table, &state, Method::GET, target, b"").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.as_ref(), PROXIED_ROSTER.as_bytes());
    }
    let rows: Vec<_> = records(home.path())
        .iter()
        .map(|row| json!([row["outcome"], row["detail"], row["native_status"]]))
        .collect();
    assert_eq!(
        rows,
        [
            json!(["match", null, 200]),
            json!(["diff", "/entries/0/attention/payload/since", 200]),
            json!(["diff", "/entries/0/attention/seen_at", 200]),
        ]
    );
}

#[tokio::test]
async fn compare_roster_read_reaches_the_dormant_native_handler() {
    let (backend, _) = python().await;
    let home = tempfile::tempdir().expect("home");
    let family = ATTENTION_FAMILY.get_or_init(|| AttentionFamily::new(None));
    let (state, table) = attention_state(backend, home.path(), family, RouteBackend::Compare);

    let (status, body) = send_attention(&table, &state, Method::GET, ROSTER, b"").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_ref(), PROXIED_ROSTER.as_bytes());
    let rows = records(home.path());
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["native_status"], 503,
        "native handler reports the missing store"
    );
    assert_eq!(rows[0]["detail"], "status");
}

#[tokio::test]
async fn compare_attention_mutations_call_python_only() {
    let (backend, seen) = python().await;
    let home = tempfile::tempdir().expect("home");
    let (state, table) =
        attention_state(backend, home.path(), &RosterFixture, RouteBackend::Compare);

    for (path, payload) in WRITES {
        let (status, body) = send_attention(&table, &state, Method::POST, path, payload).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body.as_ref(), WRITE_OK.as_bytes());
    }
    assert_eq!(NATIVE_WRITES.load(Ordering::SeqCst), 0);
    let received = seen.lock().expect("proxy requests");
    let expected =
        WRITES.map(|(path, payload)| ("POST".to_owned(), path.to_owned(), payload.to_vec()));
    assert_eq!(received.as_slice(), expected.as_slice());
    let rows = records(home.path());
    assert_eq!(rows.len(), WRITES.len());
    assert!(rows.iter().all(|row| row["native_status"].is_null()));
}

#[test]
fn the_registry_holds_the_attention_family_and_its_four_claims() {
    let family = FAMILIES
        .iter()
        .find(|family| family.name() == "attention")
        .expect("the registry holds the attention family");
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
    let claims: Vec<_> = family
        .route_claims()
        .iter()
        .map(|claim| (claim.method.clone(), claim.path))
        .collect();
    assert_eq!(
        claims,
        [
            (Some(Method::GET), PathMatch::Exact(ROSTER)),
            (
                Some(Method::POST),
                PathMatch::Template("/api/attention/{}/metadata"),
            ),
            (
                Some(Method::POST),
                PathMatch::Template("/api/attention/{}/seen"),
            ),
            (
                Some(Method::POST),
                PathMatch::Template("/api/attention/{}/respond"),
            ),
        ],
    );
}

/// Sends the roster read and the three writes through the registered families, and returns each
/// answer with the requests Python got.
async fn registered_attention(
    routes: BTreeMap<String, RouteBackend>,
) -> Result<(Vec<(StatusCode, Value)>, Vec<String>)> {
    let (backend, seen) = python().await;
    let home = tempfile::tempdir()?;
    let (state, _) = attention_state(backend, home.path(), &RosterFixture, RouteBackend::Proxy);
    let table = RouteTable::new(FAMILIES, &routes, &state);
    let door = FrontDoor::new(state, table);
    let respond = json!({
        "attention_id": "episode", "fingerprint": REPLAY_FINGERPRINT, "answer": {"option": 1},
    })
    .to_string();
    let mut answers = Vec::new();
    for (method, path, body) in [
        (Method::GET, ROSTER, b"".as_slice()),
        (Method::POST, WRITES[0].0, WRITES[0].1),
        (Method::POST, WRITES[1].0, WRITES[1].1),
        (Method::POST, WRITES[2].0, respond.as_bytes()),
    ] {
        let request = attention_request(method, path, body);
        let peer = ([127, 0, 0, 1], 8080).into();
        let response = tokio::time::timeout(TIMEOUT, door.handle(request, peer, false)).await?;
        let status = response.status();
        let body = response.into_body().collect().await?.to_bytes();
        answers.push((status, serde_json::from_slice(&body)?));
    }
    let received = seen.lock().expect("proxy requests");
    let received = received.iter().map(|(_, path, _)| path.clone()).collect();
    Ok((answers, received))
}

#[tokio::test]
async fn default_routes_send_every_attention_request_to_python() -> Result<()> {
    let (answers, received) = registered_attention(BTreeMap::new()).await?;
    assert_eq!(
        received,
        [ROSTER, WRITES[0].0, WRITES[1].0, WRITES[2].0],
        "each request reaches Python once",
    );
    let statuses: Vec<_> = answers.iter().map(|(status, _)| *status).collect();
    let created = StatusCode::CREATED;
    assert_eq!(statuses, [StatusCode::OK, created, created, created]);
    Ok(())
}

#[tokio::test]
async fn native_routes_answer_every_attention_request_without_python() -> Result<()> {
    let routes = BTreeMap::from([("attention".to_owned(), RouteBackend::Native)]);
    let (answers, received) = registered_attention(routes).await?;
    assert_eq!(received, Vec::<String>::new(), "Python gets no request");
    let missing_store = (
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"detail": {"code": "attention_unavailable"}}),
    );
    assert_eq!(answers, vec![missing_store; 4]);
    Ok(())
}

const REPLAY_SESSION: &str = "00000000-0000-4000-8000-000000000101";
const ADDED_SESSION: &str = "00000000-0000-4000-8000-000000000102";
const REPLAY_FINGERPRINT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REPLAY_ANSWER: &str = "synthetic free answer\nsecond line";

#[derive(Default)]
struct ReplayTerminal(Mutex<Vec<(String, String, String)>>);

impl AttentionHost for ReplayTerminal {
    fn response_terminal<'a>(
        &'a self,
        entry: &'a AttentionState,
        caller: &'a Caller,
    ) -> BoxFut<'a, Result<Box<dyn ResponseTerminal + 'a>, ResponseTargetError>> {
        Box::pin(async move {
            if entry.session_id.as_deref() != Some(REPLAY_SESSION)
                || !matches!(caller, Caller::BreakGlass)
            {
                return Err(ResponseTargetError::MachineNotOwned);
            }
            Ok(Box::new(self) as Box<dyn ResponseTerminal>)
        })
    }

    fn wake_state(&self, _: Uuid) -> BoxFut<'_, Result<Option<WakeState>, DomainError>> {
        Box::pin(async { panic!("attention replay must not read wake state") })
    }

    fn lock_terminal<'a>(&'a self, _: &'a str) -> BoxFut<'a, Option<Box<dyn WakeTerminal + 'a>>> {
        Box::pin(async { panic!("attention replay must not lock a wake terminal") })
    }

    fn node_composer<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFut<'a, NodeComposer> {
        Box::pin(async { panic!("attention replay must not read a node composer") })
    }

    fn wake_sdk<'a>(&'a self, _: Uuid, _: &'a str) -> BoxFut<'a, WakeEffect> {
        Box::pin(async { panic!("attention replay must not wake a session") })
    }

    fn record_wake(&self, _: Uuid, _: DateTime<Utc>) -> BoxFut<'_, ()> {
        Box::pin(async { panic!("attention replay must not record a wake") })
    }
}

impl ResponseTerminal for &ReplayTerminal {
    fn is_remote(&self) -> bool {
        false
    }

    fn fingerprint(&self) -> BoxFut<'_, Result<String, ResponseTargetError>> {
        Box::pin(async { Ok(REPLAY_FINGERPRINT.to_owned()) })
    }

    fn write<'a>(
        &'a self,
        action_key: &'a str,
        fingerprint: &'a str,
        answer: &'a AttentionAnswer,
    ) -> BoxFut<'a, ResponseWrite> {
        Box::pin(async move {
            let AttentionAnswer::Text(text) = answer else {
                panic!("the fixture responds with free text");
            };
            self.0.lock().expect("fixture terminal writes").push((
                action_key.to_owned(),
                fingerprint.to_owned(),
                text.clone(),
            ));
            ResponseWrite::Delivered
        })
    }

    fn redetect(&self) -> BoxFut<'_, ()> {
        Box::pin(async { panic!("a delivered answer should not redetect") })
    }
}

fn replay_transition<'a>(
    entry: &'a str,
    session: &'a str,
    reason: &'a str,
) -> AttentionTransition<'a> {
    AttentionTransition {
        entry_id: entry,
        session_id: Some(session),
        state: Some("blocked"),
        reason: Some(reason),
        kind: Some("actionable"),
        fingerprint: Some(REPLAY_FINGERPRINT),
        ..AttentionTransition::default()
    }
}

fn replay_store(url: &str, events: Arc<Mutex<Vec<Value>>>) -> Result<Arc<AttentionStore>> {
    let pool = Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-attention-native-replay".into(),
            acquire_timeout: TIMEOUT,
        },
    )?;
    let now = Utc::now();
    let instant = Instant::now();
    Ok(Arc::new(AttentionStore::new(
        pool,
        move || (now, instant),
        move |event| {
            let events = Arc::clone(&events);
            Box::pin(async move { events.lock().expect("fixture publications").push(event) })
        },
    )))
}

async fn replay_request(
    door: &FrontDoor,
    method: Method,
    path: &str,
    body: &[u8],
) -> Result<Value> {
    let request = attention_request(method, path, body);
    let response = tokio::time::timeout(
        TIMEOUT,
        door.handle(request, ([127, 0, 0, 1], 8080).into(), false),
    )
    .await?;
    let status = response.status();
    let response = response.into_body().collect().await?.to_bytes();
    assert_eq!(status, StatusCode::OK, "{path}: {response:?}");
    Ok(serde_json::from_slice(&response)?)
}

fn roster_entry<'a>(roster: &'a Value, entry: &str) -> Option<&'a Value> {
    roster["entries"]
        .as_array()?
        .iter()
        .find(|row| row["entry_id"] == entry)
}

#[tokio::test]
async fn native_attention_replays_routes_and_reconciles_restart() -> Result<()> {
    let database = tokio::task::spawn_blocking(crate::fixture_database::ready_database)
        .await?
        .context("isolated attention replay database")?;
    let (sql, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
    tokio::spawn(connection);
    sql.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash) VALUES
           ('00000000-0000-4000-8000-000000000001', 'replay@example.test', 'Fixture', 'fixture');
         INSERT INTO machines (id, hostname, owner_user_id) VALUES
           ('00000000-0000-4000-8000-000000000002', 'attention-fixture', '00000000-0000-4000-8000-000000000001');
         INSERT INTO projects (id, name) VALUES ('00000000-0000-4000-8000-000000000003', 'attention-replay');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, status) VALUES
           ('{REPLAY_SESSION}', 'synthetic-seat-a', '00000000-0000-4000-8000-000000000002',
            'codex', '00000000-0000-4000-8000-000000000003', 'active'),
           ('{ADDED_SESSION}', 'synthetic-seat-b', '00000000-0000-4000-8000-000000000002',
            'codex', '00000000-0000-4000-8000-000000000003', 'active');
         INSERT INTO tasks (id, project_id, title, claimed_by_session_id) VALUES
           ('00000000-0000-4000-8000-000000000201', '00000000-0000-4000-8000-000000000003',
            'Fixture claim', '{REPLAY_SESSION}');
         CREATE FUNCTION reject_attention_commit() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN RAISE EXCEPTION 'fixture deferred attention rollback'; END;
         $$;
         CREATE CONSTRAINT TRIGGER reject_attention_commit AFTER INSERT ON attention_states
           DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
           WHEN (NEW.reason = 'fixture-rollback') EXECUTE FUNCTION reject_attention_commit();"
    )).await?;

    let entry = format!("session:{REPLAY_SESSION}");
    let added = format!("session:{ADDED_SESSION}");
    let events = Arc::new(Mutex::new(Vec::new()));
    let store = replay_store(database.url(), Arc::clone(&events))?;
    let terminal = Arc::new(ReplayTerminal::default());
    let family = Box::leak(Box::new(
        AttentionFamily::new(Some(Arc::clone(&store))).with_attention_host(terminal.clone()),
    ));
    let home = tempfile::tempdir()?;
    let (backend, proxied) = python().await;
    let (state, table) = attention_state(backend, home.path(), family, RouteBackend::Native);
    let door = FrontDoor::new(state, table);
    let first = replay_request(&door, Method::GET, ROSTER, b"").await?;
    assert_eq!(first["seq"], 0);
    assert_eq!(
        roster_entry(&first, &entry).context("first claimed seat")?["task"]["title"],
        "Fixture claim"
    );
    assert!(roster_entry(&first, &added).is_none());

    // The cache recording adds a visible seat while the attention cursor is unchanged.
    sql.execute(
        "INSERT INTO tasks (id, project_id, title, claimed_by_session_id)
         SELECT '00000000-0000-4000-8000-000000000202', project_id, 'New claim', id
           FROM sessions WHERE external_id = 'synthetic-seat-b'",
        &[],
    )
    .await?;
    let fresh = replay_request(&door, Method::GET, ROSTER, b"").await?;
    assert_eq!(fresh["epoch"], first["epoch"]);
    assert_eq!(fresh["seq"], first["seq"]);
    assert_eq!(
        roster_entry(&fresh, &added).context("newly claimed seat")?["task"]["title"],
        "New claim"
    );

    // The deferred trigger fails at commit, after the insert itself succeeded.
    assert!(
        store
            .transition(replay_transition(&added, ADDED_SESSION, "fixture-rollback"))
            .await
            .is_err()
    );
    let rolled_back = replay_request(&door, Method::GET, ROSTER, b"").await?;
    assert_eq!(
        rolled_back, fresh,
        "a rolled-back write must not move the roster cursor"
    );
    assert!(events.lock().expect("fixture publications").is_empty());
    assert!(
        sql.query_opt(
            "SELECT entry_id FROM attention_states WHERE entry_id = $1",
            &[&added]
        )
        .await?
        .is_none()
    );

    let episode = store
        .transition(replay_transition(&entry, REPLAY_SESSION, "question"))
        .await?
        .current
        .context("open attention episode")?;
    let recorded_metadata: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/agents_http_attention_metadata_set.json"
    ))?;
    let metadata = replay_request(
        &door,
        Method::POST,
        &format!("/api/attention/{entry}/metadata"),
        &serde_json::to_vec(&recorded_metadata["request"]["body"])?,
    )
    .await?;
    assert_eq!(
        metadata["status"],
        recorded_metadata["response"]["body"]["status"]
    );
    assert_eq!(metadata["entry_id"], entry);
    assert_eq!(
        metadata["metadata"]["text"],
        recorded_metadata["response"]["body"]["metadata"]["text"]
    );

    let seen = replay_request(
        &door,
        Method::POST,
        &format!("/api/attention/{entry}/seen"),
        &serde_json::to_vec(&json!({"attention_id": episode.attention_id}))?,
    )
    .await?;
    assert_eq!(seen, json!({"status": "seen", "entry_id": entry}));
    let annotated = replay_request(&door, Method::GET, ROSTER, b"").await?;
    let annotated_entry =
        roster_entry(&annotated, &entry).context("annotated episode on roster")?;
    assert!(annotated_entry["attention"]["seen_at"].is_string());
    assert_eq!(annotated_entry["metadata"], metadata["metadata"]);
    assert_eq!(annotated["seq"], 3);

    let response = replay_request(
        &door,
        Method::POST,
        &format!("/api/attention/{entry}/respond"),
        &serde_json::to_vec(&json!({"attention_id": episode.attention_id,
            "fingerprint": REPLAY_FINGERPRINT, "answer": {"text": REPLAY_ANSWER}}))?,
    )
    .await?;
    assert_eq!(response, json!({"status": "accepted", "entry_id": entry}));
    assert_eq!(
        terminal
            .0
            .lock()
            .expect("fixture terminal writes")
            .as_slice(),
        &[(
            format!("attention-respond:{}", episode.attention_id),
            REPLAY_FINGERPRINT.to_owned(),
            REPLAY_ANSWER.to_owned()
        ),]
    );
    let resolved = replay_request(&door, Method::GET, ROSTER, b"").await?;
    assert!(roster_entry(&resolved, &entry).context("resolved seat")?["attention"].is_null());
    assert_eq!(resolved["seq"], 4);

    store
        .transition(replay_transition(&entry, REPLAY_SESSION, "question"))
        .await?;
    let before_restart = replay_request(&door, Method::GET, ROSTER, b"").await?;
    let previous =
        roster_entry(&before_restart, &entry).context("durable episode before restart")?;
    assert!(previous["attention"].is_object());
    assert!(previous["metadata"].is_object());
    assert_eq!(before_restart["seq"], 5);
    assert_eq!(events.lock().expect("fixture publications").len(), 5);

    let restarted_events = Arc::new(Mutex::new(Vec::new()));
    let restarted = replay_store(database.url(), Arc::clone(&restarted_events))?;
    let family = Box::leak(Box::new(AttentionFamily::new(Some(restarted))));
    let restart_home = tempfile::tempdir()?;
    let (state, table) =
        attention_state(backend, restart_home.path(), family, RouteBackend::Native);
    let restarted_door = FrontDoor::new(state, table);
    let reconciled = replay_request(&restarted_door, Method::GET, ROSTER, b"").await?;
    let current = roster_entry(&reconciled, &entry).context("durable episode after restart")?;
    assert_ne!(reconciled["epoch"], before_restart["epoch"]);
    assert_eq!(reconciled["seq"], 0);
    assert_eq!(current["attention"], previous["attention"]);
    assert!(current["metadata"].is_null());
    assert!(
        restarted_events
            .lock()
            .expect("fixture publications")
            .is_empty()
    );
    assert!(proxied.lock().expect("proxy requests").is_empty());

    let citations: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/turn_attention/waivers_fixture.json"
    ))?;
    let log = CompareLog::open(home.path())?;
    log.append(&super::Record {
        path: ROSTER.to_owned(),
        ..record(100, "attention", Outcome::Verified)
    });
    for citation in citations["waivers"]
        .as_array()
        .context("recorded waiver citations")?
    {
        assert_eq!(citation["surface"], "HTTP GET /api/attention/roster");
        let id = citation["id"].as_str().context("waiver ID")?;
        let decision = citation["plan_entry"]["decision"]
            .as_str()
            .context("waiver decision")?;
        let case = citation["cases"][0]
            .as_str()
            .context("waived corpus case")?;
        log.append(&super::Record {
            path: ROSTER.to_owned(),
            detail: Some(case.to_owned()),
            ..waived(101, "attention", id, decision)
        });
    }
    let waivers = WaiverManifest::parse(include_str!("compare_attention/detached-waivers.json"))?;
    let result = report(&log_path(home.path()), None, &waivers);
    assert!(
        result.is_ok(),
        "the native roster assertions must resolve their fixture waivers: {result:?}"
    );
    let summary = serde_json::to_value(result?)?;
    assert_eq!(
        summary["families"]["attention"],
        json!({"verified": 1, "waived": 2})
    );
    Ok(())
}
